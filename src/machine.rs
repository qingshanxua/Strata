//! Build an independent VM directory. Never registers or starts the guest.
use crate::{
    flow::*,
    media::{self, Media},
};
use anyhow::{Context, Result, ensure};
use std::{
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};
use uuid::Uuid;
use vdisk::Format;
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Platform {
    Vmware,
    VirtualBox,
    HyperV,
}
impl Platform {
    pub fn name(self) -> &'static str {
        match self {
            Self::Vmware => "VMware",
            Self::VirtualBox => "VirtualBox",
            Self::HyperV => "VHDX",
        }
    }
    fn format(self) -> Format {
        match self {
            Self::Vmware => Format::Vmdk,
            Self::VirtualBox => Format::Vdi,
            Self::HyperV => Format::Vhdx,
        }
    }
}
#[derive(Clone)]
pub struct Plan {
    pub platform: Platform,
    pub ram_mib: u32,
    pub cpus: u32,
    pub uefi: bool,
    pub windows: bool,
}
impl Default for Plan {
    fn default() -> Self {
        Self {
            platform: Platform::Vmware,
            ram_mib: 4096,
            cpus: 2,
            uefi: true,
            windows: true,
        }
    }
}
fn vmx(p: &Plan, name: &str) -> String {
    let ram = p.ram_mib;
    let cpus = p.cpus;
    let boot = if p.uefi { "efi" } else { "bios" };
    let guest = if p.windows {
        "windows9-64"
    } else {
        "otherlinux-64"
    };
    format!(
        r#".encoding = "UTF-8"
config.version = "8"
virtualHW.version = "19"
displayName = "{name}"
guestOS = "{guest}"
firmware = "{boot}"
numvcpus = "{cpus}"
memsize = "{ram}"
sata0.present = "TRUE"
sata0:0.present = "TRUE"
sata0:0.fileName = "System.vmdk"
sata0:0.deviceType = "disk"
sata0:0.redo = ""
ethernet0.present = "FALSE"
usb.present = "FALSE"
floppy0.present = "FALSE"
sound.present = "FALSE"
isolation.tools.hgfs.disable = "TRUE"
tools.syncTime = "FALSE"
"#
    )
}
fn vbox(p: &Plan, name: &str, disk: Uuid) -> String {
    let d = disk.braced();
    let id = Uuid::new_v4().braced();
    let ram = p.ram_mib;
    let cpus = p.cpus;
    let boot = if p.uefi { "EFI" } else { "BIOS" };
    let guest = if p.windows {
        "Windows10_64"
    } else {
        "Linux_64"
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<VirtualBox xmlns="http://www.virtualbox.org/" version="1.16-windows">
  <Machine uuid="{id}" name="{name}" OSType="{guest}" snapshotFolder="Snapshots">
    <MediaRegistry>
      <HardDisks><HardDisk uuid="{d}" location="System.vdi" format="VDI" type="Normal"/></HardDisks>
    </MediaRegistry>
    <Hardware>
      <CPU count="{cpus}"><PAE enabled="true"/><LongMode enabled="true"/></CPU>
      <Memory RAMSize="{ram}"/>
      <Firmware type="{boot}"/>
      <Boot><Order position="1" device="HardDisk"/></Boot>
      <Display controller="VBoxSVGA" VRAMSize="96"/>
      <BIOS><IOAPIC enabled="true"/></BIOS>
      <Network><Adapter slot="0" enabled="false" type="82540EM"/></Network>
      <AudioAdapter enabled="false"/>
    </Hardware>
    <StorageControllers>
      <StorageController name="SATA" type="AHCI" PortCount="1" useHostIOCache="false" Bootable="true">
        <AttachedDevice type="HardDisk" port="0" device="0"><Image uuid="{d}"/></AttachedDevice>
      </StorageController>
    </StorageControllers>
  </Machine>
</VirtualBox>
"#
    )
}
fn vdi_uuid(path: &Path) -> Result<Uuid> {
    let mut f = regular(path)?;
    ensure!(
        read_at(&mut f, 64, 4)? == 0xbeda107fu32.to_le_bytes(),
        "VDI 文件头签名不符"
    );
    f.seek(SeekFrom::Start(392))?;
    let mut b = [0; 16];
    f.read_exact(&mut b)?;
    let id = Uuid::from_bytes_le(b);
    ensure!(!id.is_nil(), "VDI 缺少有效标识");
    Ok(id)
}
/// Only the new directory is published, with all disk and VM files ready.
pub fn export(media: &Media, parent: &Path, plan: &Plan, m: &Meter) -> Result<PathBuf> {
    ensure!(parent.is_dir(), "请选择存放虚拟机的目录");
    ensure!(
        (512..=262144).contains(&plan.ram_mib)
            && plan.ram_mib.is_multiple_of(4)
            && (1..=64).contains(&plan.cpus),
        "内存须为 512–262144 MiB 的 4 MiB 整倍数，处理器数为 1–64"
    );
    ensure!(
        media.sector == 512 || plan.platform == Platform::HyperV,
        "4Kn 来源请选择 VHDX"
    );
    let name = format!(
        "Strata-{}-{}",
        plan.platform.name(),
        &Uuid::new_v4().simple().to_string()[..8]
    );
    let dest = parent.join(&name);
    media.source.protect(&dest)?;
    let tmp = tempfile::Builder::new()
        .prefix(".strata-vm-")
        .tempdir_in(parent)?;
    let fmt = plan.platform.format();
    let out = tmp.path().join(format!("System.{}", fmt.extension()));
    media::convert(media, &out, fmt, m)?;
    let exported = Media::image(&out, None, None, m)?;
    ensure!(exported.len == media.len, "输出虚拟盘长度不匹配");
    let hash = hash_range(&mut exported.source.open(m)?, 0, media.len, m)?;
    let verified = if media.source.physical().is_none() {
        let baseline = hash_range(&mut media.source.open(m)?, 0, media.len, m)?;
        ensure!(baseline == hash, "导出后与源盘内容不一致");
        true
    } else {
        false
    };
    match plan.platform {
        Platform::Vmware => save(&tmp.path().join("Strata.vmx"), vmx(plan, &name).as_bytes())?,
        Platform::VirtualBox => save(
            &tmp.path().join("Strata.vbox"),
            vbox(plan, &name, vdi_uuid(&out)?).as_bytes(),
        )?,
        Platform::HyperV => {}
    }
    let msg = format!(
        "盘序  ·  {}\r\n逻辑容量  {} 字节\r\n逻辑扇区  {} B\r\n逻辑数据 SHA-256  {}\r\n{}\r\n{}\r\n{}\r\n",
        plan.platform.name(),
        media.len,
        media.sector,
        hash,
        if verified {
            "新旧镜像逐字节摘要一致。"
        } else {
            "已计算输出摘要。物理源仅读取一次，运行中的系统可能不一致。"
        },
        match plan.platform {
            Platform::HyperV => "仅导出了 VHDX 文件，可在虚拟机管理器中作为现有磁盘连接。",
            Platform::Vmware =>
                "用 VMware 打开 Strata.vmx。若配置版本不兼容，可手工连接 System.vmdk。",
            Platform::VirtualBox =>
                "用 VirtualBox 添加 Strata.vbox。若配置版本不兼容，可手工连接 System.vdi。",
        },
        "未注册或启动虚拟机。请检查客体引导、存储控制器、加密状态和系统许可。"
    );
    save(&tmp.path().join("说明.txt"), msg.as_bytes())?;
    m.check()?;
    ensure!(!dest.try_exists()?, "目标目录已存在，请重试");
    // Windows refuses to replace a preexisting directory with rename.
    publish(tmp.path(), &dest).context("发布虚拟机目录失败")?;
    let _ = tmp.keep();
    Ok(dest)
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn standalone_configs_and_identity() -> Result<()> {
        let root = tempfile::tempdir()?;
        let p = root.path().join("test.img");
        let m = Meter::default();
        let mut src = vec![0u8; 4 << 20];
        src[12345] = 27;
        src[900000] = 74;
        save(&p, &src)?;
        let disk = Media::image(&p, None, None, &m)?;
        for platform in [Platform::VirtualBox, Platform::Vmware, Platform::HyperV] {
            let dir = export(
                &disk,
                root.path(),
                &Plan {
                    platform,
                    ..Default::default()
                },
                &m,
            )?;
            let f = dir.join(format!("System.{}", platform.format().extension()));
            let mut d = vdisk::Disk::from_file(regular(&f)?)?;
            ensure!(read_at(&mut d, 0, src.len())? == src, "导出逻辑内容不一致");
            if platform == Platform::VirtualBox {
                let xml = fs::read_to_string(dir.join("Strata.vbox"))?;
                let id = vdi_uuid(&f)?.braced().to_string();
                assert_eq!(xml.matches(&id).count(), 2);
                let mut reader = quick_xml::Reader::from_str(&xml);
                while reader.read_event()? != quick_xml::events::Event::Eof {}
            }
            if platform == Platform::Vmware {
                let vmx = fs::read_to_string(dir.join("Strata.vmx"))?;
                assert!(vmx.contains("System.vmdk") && vmx.contains("firmware = \"efi\""));
            }
        }
        assert!(
            export(
                &disk,
                root.path(),
                &Plan {
                    cpus: 0,
                    ..Default::default()
                },
                &m
            )
            .is_err()
        );
        Ok(())
    }
}
