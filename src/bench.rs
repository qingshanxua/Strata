//! File-backed workloads. A test always owns a newly created file marked
//! DELETE_ON_CLOSE. A path to an existing file, a raw disk or a network share
//! is not accepted. No existing file can be truncated by this module.
mod request;
mod worker;
use crate::flow::Meter;
use anyhow::{Context, Result, ensure};
use request::Request;
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions},
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED,
    FILE_FLAG_WRITE_THROUGH, GetDiskFreeSpaceExW, GetDriveTypeW, GetVolumePathNameW,
};
const PAGE: usize = 4096;
const MIB: usize = 1 << 20;
const TILE: usize = 16 << 20;

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Read,
    Write,
    Mixed,
}
impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Read => "读取",
            Self::Write => "写入",
            Self::Mixed => "混合",
        }
    }
}
#[derive(Clone, Copy, Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Load {
    pub mode: Mode,
    pub random: bool,
    pub kib: u32,
    pub queue: u32,
    pub threads: u32,
}
impl Load {
    pub fn label(&self) -> String {
        let sizes = if self.kib < 1024 {
            format!("{} KiB", self.kib)
        } else {
            format!("{} MiB", self.kib / 1024)
        };
        format!(
            "{}{}   {}   Q{} T{}",
            if self.random { "随机" } else { "顺序" },
            self.mode.label(),
            sizes,
            self.queue,
            self.threads
        )
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub mib: u32,
    pub seconds: u32,
    pub noise: bool,
    pub write_through: bool,
    pub limit_mib: u32,
    pub loads: Vec<Load>,
}
impl Default for Plan {
    fn default() -> Self {
        Self {
            mib: 128,
            seconds: 5,
            noise: true,
            write_through: false,
            limit_mib: 1024,
            loads: vec![
                Load {
                    mode: Mode::Read,
                    random: false,
                    kib: 1024,
                    queue: 4,
                    threads: 1,
                },
                Load {
                    mode: Mode::Write,
                    random: false,
                    kib: 1024,
                    queue: 4,
                    threads: 1,
                },
            ],
        }
    }
}
impl Plan {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (16..=8192).contains(&self.mib) && self.mib.is_multiple_of(8),
            "测试文件为 16 至 8192 MiB 且为 8 MiB 的整数倍"
        );
        ensure!(
            (1..=60).contains(&self.seconds),
            "每项测速时间为 1 至 60 秒"
        );
        ensure!(
            (8..=16384).contains(&self.limit_mib),
            "每组写入上限为 8 至 16384 MiB"
        );
        ensure!((1..=4).contains(&self.loads.len()), "请选择 1 至 4 组任务");
        for v in &self.loads {
            ensure!(
                v.kib.is_power_of_two() && (4..=8192).contains(&v.kib),
                "请求块必须是 4 KiB 至 8 MiB 之间的二次幂"
            );
            ensure!(
                (1..=64).contains(&v.threads) && (1..=512).contains(&v.queue),
                "线程数或队列深度超出范围"
            );
            let outstanding = v.queue * v.threads;
            ensure!(
                outstanding <= 512 && outstanding * v.kib <= 128 * 1024,
                "总队列上限 512，同时提交的缓冲区上限 128 MiB"
            );
            ensure!(
                outstanding * v.kib <= self.mib * 1024,
                "测试文件小于并行请求总大小"
            );
            if v.mode != Mode::Read {
                ensure!(
                    v.threads * v.kib <= self.limit_mib * 1024,
                    "写入上限至少为每线程一个块"
                )
            }
        }
        Ok(())
    }
    pub fn max_write_mib(&self) -> u64 {
        u64::from(self.mib)
            + u64::from(self.limit_mib)
                * self.loads.iter().filter(|v| v.mode != Mode::Read).count() as u64
    }
}

#[derive(Serialize, Debug)]
pub struct Statistics {
    pub operations: u64,
    pub bytes: u64,
    pub mib_s: f64,
    pub iops: f64,
    pub mean_us: f64,
    pub p95_us: u64,
    pub worst_us: u64,
    pub min_mib_s: f64,
    pub max_mib_s: f64,
    pub samples_mib_s: Vec<f32>,
}
#[derive(Serialize, Debug)]
pub struct ResultRow {
    pub load: Load,
    pub elapsed: f64,
    pub limit_reached: bool,
    pub read: Statistics,
    pub write: Statistics,
}
#[derive(Serialize)]
pub struct Report {
    pub plan: Plan,
    pub rows: Vec<ResultRow>,
    pub verified_bytes: u64,
    pub written_bytes: u64,
    pub checks: String,
}

pub fn folder(dir: &Path) -> Result<PathBuf> {
    ensure!(dir.is_dir(), "需选择一个已有的本地目录");
    let dir = dir.canonicalize()?;
    let text = dir.as_os_str().to_string_lossy();
    let name = text.strip_prefix(r"\\?\").unwrap_or(&text);
    let b = name.as_bytes();
    ensure!(
        b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1..3] == *b":\\"
            && !name[2..].contains(':'),
        "仅支持本地盘符对应的普通目录"
    );
    let wide = dir.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let mut root = vec![0u16; 32768];
    let ok = unsafe { GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error()).context("没有识别目录的文件系统");
    }
    ensure!(
        matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3),
        "请在本地固定盘或可移动盘的普通目录中测试"
    );
    Ok(dir)
}
fn create(dir: &Path, plan: &Plan) -> Result<(File, PathBuf)> {
    let mut path = dir.as_os_str().encode_wide().collect::<Vec<_>>();
    if path.last() != Some(&92) {
        path.push(92)
    }
    path.push(0);
    let mut avail = 0u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut avail,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error()).context("无法核对可用空间");
    }
    ensure!(
        avail >= (u64::from(plan.mib) + 512) << 20,
        "空间不足，需额外保留 512 MiB"
    );
    let new = dir.join(format!("strata-io-{}.tmp", uuid::Uuid::new_v4()));
    let mut flags = FILE_FLAG_NO_BUFFERING | FILE_FLAG_DELETE_ON_CLOSE | FILE_FLAG_OVERLAPPED;
    if plan.write_through {
        flags |= FILE_FLAG_WRITE_THROUGH
    }
    let file = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .share_mode(0)
        .custom_flags(flags)
        .open(&new)
        .context("无法创建关闭即删除的无缓存文件")?;
    Ok((file, new))
}
fn prepare(file: &File, noise: bool, marks: &mut [u16], tile: &[u8], m: &Meter) -> Result<()> {
    let mut request = Request::new(file, MIB)?;
    let len = (marks.len() * PAGE) as u64;
    m.begin("创建临时文件并写入初始内容", len, true);
    for (i, chunk) in marks
        .as_chunks_mut::<{ MIB / PAGE }>()
        .0
        .iter_mut()
        .enumerate()
    {
        m.check()?;
        let start = i * MIB % TILE;
        if noise {
            request.bytes().copy_from_slice(&tile[start..start + MIB]);
            for (j, val) in chunk.iter_mut().enumerate() {
                *val = (start / PAGE + j) as u16
            }
        }
        request.submit((i * MIB) as u64, true)?;
        request.complete(m)?;
        m.progress(((i + 1) * MIB) as u64, len);
    }
    file.sync_all()?;
    ensure!(file.metadata()?.len() == len, "文件长度与请求不符");
    Ok(())
}
fn verify(file: &File, marks: &[u16], tile: &[u8], m: &Meter) -> Result<()> {
    let mut request = Request::new(file, MIB)?;
    let len = (marks.len() * PAGE) as u64;
    m.begin("逐页回读测速文件", len, true);
    for (i, chunk) in marks.as_chunks::<{ MIB / PAGE }>().0.iter().enumerate() {
        m.check()?;
        request.submit((i * MIB) as u64, false)?;
        request.complete(m)?;
        for (j, &value) in chunk.iter().enumerate() {
            let expected = value as usize * PAGE;
            ensure!(
                request.bytes()[j * PAGE..(j + 1) * PAGE] == tile[expected..expected + PAGE],
                "回读内容不一致，文件偏移 {} B",
                i * MIB + j * PAGE
            )
        }
        m.progress(((i + 1) * MIB) as u64, len);
    }
    Ok(())
}
pub fn run(directory: &Path, plan: &Plan, m: &Meter) -> Result<Report> {
    plan.validate()?;
    m.check()?;
    let dir = folder(directory)?;
    let (file, name) = create(&dir, plan)?;
    let bytes = plan.mib as usize * MIB;
    let mut tile = vec![0u8; TILE];
    if plan.noise {
        getrandom::fill(&mut tile).map_err(|_| anyhow::anyhow!("测试数据生成失败"))?
    }
    let mut marks = vec![0u16; bytes / PAGE];
    prepare(&file, plan.noise, &mut marks, &tile, m)?;
    let mut rows = Vec::new();
    for (i, &load) in plan.loads.iter().enumerate() {
        m.check()?;
        m.begin(
            format!("{}/{}  {}", i + 1, plan.loads.len(), load.label()),
            plan.seconds as u64 * 1000,
            false,
        );
        let result = worker::measure(&file, &tile, &mut marks, plan, load, m)?;
        file.sync_all()?;
        rows.push(result);
    }
    verify(&file, &marks, &tile, m)?;
    drop(file);
    ensure!(
        !name.try_exists()?,
        "临时文件仍存在，请检查 {}",
        name.display()
    );
    let written = bytes as u64 + rows.iter().map(|v| v.write.bytes).sum::<u64>();
    Ok(Report {
        plan: plan.clone(),
        rows,
        verified_bytes: bytes as u64,
        written_bytes: written,
        checks: "新建文件、无系统文件缓存、分组刷新、4 KiB 逐页回读、关闭后清理".into(),
    })
}
