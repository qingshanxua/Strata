//! 纯 Rust XFS v5 卷格式化器（crc=1, finobt=1, ftype=1）。
//! 按标准 XFS v5 磁盘格式构造多 AG 超级块、AGF、AGI、AGFL、
//! `AB3B`/`AB3C`/`IAB3`/`FIB3` B+ 树、根/实时元数据 inode chunk、
//! 干净内部日志 unmount 记录及全部小端序 CRC32C 校验和。
use crate::format::zero;
use crate::util::*;
use std::io::{Result, Seek, Write};
use uuid::Uuid;

const XFS_SB_MAGIC: u32 = 0x5846_5342; // "XFSB"
const XFS_AGF_MAGIC: u32 = 0x5841_4746; // "XAGF"
const XFS_AGI_MAGIC: u32 = 0x5841_4749; // "XAGI"
const XFS_AGFL_MAGIC: u32 = 0x5841_464C; // "XAFL"
const XFS_ABTB_CRC_MAGIC: u32 = 0x4142_3342; // "AB3B"
const XFS_ABTC_CRC_MAGIC: u32 = 0x4142_3343; // "AB3C"
const XFS_IBT_CRC_MAGIC: u32 = 0x4941_4233; // "IAB3"
const XFS_FIBT_CRC_MAGIC: u32 = 0x4649_4233; // "FIB3"
const XLOG_HEADER_MAGIC: u32 = 0xFEED_BABE;

/// XFS v5 versionnum: VERSION_5(5) | ATTR(0x0010) | NLINK(0x0020) | ALIGN(0x0040)
/// | DALIGN(0x0080) | LOGV2(0x0400) | EXTFLG(0x1000) | DIRV2(0x2000) | MOREBITS(0x8000)
const XFS_SB_VERSION_5_STD: u16 = 0xB4A5;
/// 当 sectsize > 512 时附加 XFS_SB_VERSION_SECTORBIT (0x0800)
const XFS_SB_VERSION_SECTORBIT: u16 = 0x0800;
/// features2: LAZYSBCOUNT(0x0002) | ATTR2(0x0008) | PROJID32BIT(0x0080) | CRCBIT(0x0100)
const XFS_SB_FEATURES2_STD: u32 = 0x018A;
const XFS_SB_FEAT_RO_COMPAT_FINOBT: u32 = 0x0001;
const XFS_SB_FEAT_INCOMPAT_FTYPE: u32 = 0x0001;

const INODE_SIZE: u32 = 512;
const INODES_PER_CHUNK: u32 = 64;
const AGFL_INIT_COUNT: u32 = 4;

fn w16be(b: &mut [u8], off: usize, v: u16) {
    b[off..off + 2].copy_from_slice(&v.to_be_bytes());
}
fn w32be(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_be_bytes());
}
fn w64be(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_be_bytes());
}

/// 标准 Castagnoli CRC32C（与 Linux xfs_cksum 及 volumes::xfs 一致），
/// 将 `crc_off..crc_off+4` 视为全零计算后，以小端序写回 `crc_off`。
fn stamp_crc32c(buf: &mut [u8], crc_off: usize) {
    buf[crc_off..crc_off + 4].fill(0);
    let final_crc = !ferrosys::crc32c(!0, buf);
    buf[crc_off..crc_off + 4].copy_from_slice(&final_crc.to_le_bytes());
}

fn unix_now() -> (u32, u32) {
    let dur = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    (dur.as_secs().min(u64::from(u32::MAX)) as u32, dur.subsec_nanos())
}

struct XfsGeometry {
    blocksize: u32,
    sectsize: u32,
    dblocks: u64,
    agblocks: u32,
    agcount: u32,
    agblklog: u8,
    inopblock: u32,
    inopblog: u8,
    inoalignmt: u32,
    chunk_blocks: u32,
    ag_hdr_blocks: u32,
    root_chunk_bno: u32,
    rootino: u64,
    rbmino: u64,
    rsumino: u64,
    log_ag: u32,
    log_ag_bno: u32,
    logstart: u64,
    logblocks: u32,
    fdblocks: u64,
}

impl XfsGeometry {
    fn plan(bytes: u64, sector_size: u32, cluster: u32) -> Result<Self> {
        let blocksize = if cluster == 0 {
            4096u32.max(sector_size)
        } else {
            cluster
        };
        ensure(
            matches!(blocksize, 1024 | 2048 | 4096) && blocksize >= sector_size,
            "XFS 块大小需为 1024、2048 或 4096 字节且不小于逻辑扇区",
        )?;
        ensure(
            matches!(sector_size, 512 | 1024 | 2048 | 4096),
            "XFS 扇区大小需为 512..=4096 字节的 2 次幂",
        )?;
        ensure(
            bytes >= 32 * 1024 * 1024,
            "XFS v5 格式化至少需要 32 MiB 分区容量（含多 AG 元数据与内部日志区）",
        )?;

        let bs = u64::from(blocksize);
        let dblocks = bytes / bs;
        let sectsize = sector_size;
        let inopblock = blocksize / INODE_SIZE;
        let inopblog = inopblock.ilog2() as u8;
        let chunk_blocks = INODES_PER_CHUNK / inopblock;
        // 与 mkfs.xfs v5 一致：inode 对齐块数（4 KiB 块时为 4）
        let inoalignmt = chunk_blocks.min(4).max(1);
        // 4 个 AG 头扇区（SB, AGF, AGI, AGFL）占用的块数
        let ag_hdr_blocks = (4 * sectsize).div_ceil(blocksize);
        let base_meta = ag_hdr_blocks + 4; // hdr + bno/cnt/ino/fino 4 棵树根块

        // 选择 AG 数量：确保每个 AG >= 4096 块，大卷自动扩展 AG 数不超过单 AG 上限
        let max_ag_blocks = 1u64 << 28; // 256M blocks (~1 TiB @ 4KiB)
        let mut agcount = if dblocks >= 64 * 1024 {
            4u64
        } else if dblocks >= 16 * 1024 {
            4u64
        } else {
            2u64
        };
        let min_agcount = dblocks.div_ceil(max_ag_blocks).max(2);
        if agcount < min_agcount {
            agcount = min_agcount;
        }
        // 确保末 AG 足够大
        while agcount > 2 && dblocks / agcount < 4096 {
            agcount -= 1;
        }
        let agblocks_u64 = dblocks.div_ceil(agcount);
        ensure(
            agblocks_u64 >= 4096 && agblocks_u64 <= u64::from(u32::MAX),
            "XFS 分配组块数超出合法范围",
        )?;
        let agblocks = agblocks_u64 as u32;
        let agcount_u32 = agcount as u32;
        let last_ag_blocks = (dblocks - u64::from(agcount_u32 - 1) * agblocks_u64) as u32;
        ensure(
            last_ag_blocks >= 2048,
            "XFS 末尾分配组容量不足",
        )?;
        let agblklog = agblocks_u64.next_power_of_two().ilog2() as u8;

        // AG0 根 inode chunk 起始块号（对齐到 inoalignmt，避开 AG0 元数据与 AGFL 4 块）
        let ag0_after_agfl = base_meta + AGFL_INIT_COUNT;
        let root_chunk_bno = align(u64::from(ag0_after_agfl), u64::from(inoalignmt)) as u32;
        ensure(
            root_chunk_bno + chunk_blocks < agblocks,
            "XFS AG0 空间不足以放置根 inode 区块",
        )?;
        let rootino = u64::from(root_chunk_bno) * u64::from(inopblock);
        let rbmino = rootino + 1;
        let rsumino = rootino + 2;

        // 内部日志放在中间 AG（log_ag >= 1），大小至少满足 XFS v5 最小日志块数要求
        // (4KiB 块下 xfs_repair / kernel 要求至少 ~1536 块 = 6 MiB；对 32MiB/2AG 时各 AG=4096 块，放 2048 块 = 8 MiB)
        let log_ag = agcount_u32 / 2;
        let log_ag_len = if log_ag == agcount_u32 - 1 {
            last_ag_blocks
        } else {
            agblocks
        };
        let log_ag_bno = base_meta;
        let min_log_bytes = 6 * 1024 * 1024u64; // 6 MiB（4 KiB 下为 1536 块，稳定满足 v5 crc 最小日志门槛）
        let max_log_bytes = 64 * 1024 * 1024u64;
        let target_log_blocks = (dblocks / 16)
            .clamp(min_log_bytes / bs, max_log_bytes / bs)
            .min(u64::from(log_ag_len.saturating_sub(base_meta + AGFL_INIT_COUNT + 64)));
        ensure(
            target_log_blocks >= 1024,
            "XFS 分区太小，无法分配足够大的内部日志区",
        )?;
        let logblocks = target_log_blocks as u32;
        let logstart = (u64::from(log_ag) << agblklog) | u64::from(log_ag_bno);

        // 计算全卷 fdblocks：sum(各 AG 的 freeblks + flcount)
        let mut fdblocks = 0u64;
        for ag in 0..agcount_u32 {
            let len = if ag == agcount_u32 - 1 {
                last_ag_blocks
            } else {
                agblocks
            };
            let used = if ag == 0 {
                u64::from(base_meta + chunk_blocks)
            } else if ag == log_ag {
                u64::from(base_meta + logblocks)
            } else {
                u64::from(base_meta)
            };
            // 注意：AGFL 4 块不计入 agf.freeblks，但计入全局 sb.fdblocks！
            fdblocks += u64::from(len) - used;
        }

        Ok(Self {
            blocksize,
            sectsize,
            dblocks,
            agblocks,
            agcount: agcount_u32,
            agblklog,
            inopblock,
            inopblog,
            inoalignmt,
            chunk_blocks,
            ag_hdr_blocks,
            root_chunk_bno,
            rootino,
            rbmino,
            rsumino,
            log_ag,
            log_ag_bno,
            logstart,
            logblocks,
            fdblocks,
        })
    }

    fn ag_len(&self, ag: u32) -> u32 {
        if ag == self.agcount - 1 {
            (self.dblocks - u64::from(self.agcount - 1) * u64::from(self.agblocks)) as u32
        } else {
            self.agblocks
        }
    }

    fn fs_bno_to_daddr(&self, ag: u32, ag_bno: u32) -> u64 {
        let fs_bno = u64::from(ag) * u64::from(self.agblocks) + u64::from(ag_bno);
        fs_bno * (u64::from(self.blocksize) / 512)
    }
}

fn build_sb(g: &XfsGeometry, uuid: &[u8; 16], label: &[u8; 12]) -> Vec<u8> {
    let mut sb = vec![0u8; g.sectsize as usize];
    w32be(&mut sb, 0, XFS_SB_MAGIC);
    w32be(&mut sb, 4, g.blocksize);
    w64be(&mut sb, 8, g.dblocks);
    w64be(&mut sb, 16, 0); // rblocks
    w64be(&mut sb, 24, 0); // rextents
    sb[32..48].copy_from_slice(uuid);
    w64be(&mut sb, 48, g.logstart);
    w64be(&mut sb, 56, g.rootino);
    w64be(&mut sb, 64, g.rbmino);
    w64be(&mut sb, 72, g.rsumino);
    w32be(&mut sb, 80, 1); // rextsize
    w32be(&mut sb, 84, g.agblocks);
    w32be(&mut sb, 88, g.agcount);
    w32be(&mut sb, 92, 0); // rbmblocks
    w32be(&mut sb, 96, g.logblocks);
    let versionnum = if g.sectsize > 512 {
        XFS_SB_VERSION_5_STD | XFS_SB_VERSION_SECTORBIT
    } else {
        XFS_SB_VERSION_5_STD
    };
    w16be(&mut sb, 100, versionnum);
    w16be(&mut sb, 102, g.sectsize as u16);
    w16be(&mut sb, 104, INODE_SIZE as u16);
    w16be(&mut sb, 106, g.inopblock as u16);
    sb[108..120].copy_from_slice(label);
    sb[120] = g.blocksize.ilog2() as u8;
    sb[121] = g.sectsize.ilog2() as u8;
    sb[122] = INODE_SIZE.ilog2() as u8;
    sb[123] = g.inopblog;
    sb[124] = g.agblklog;
    sb[125] = 0; // rextslog
    sb[126] = 0; // inprogress
    sb[127] = 25; // imax_pct
    w64be(&mut sb, 128, u64::from(INODES_PER_CHUNK)); // icount = 64
    w64be(&mut sb, 136, u64::from(INODES_PER_CHUNK - 3)); // ifree = 61 (root + rbm + rsum)
    w64be(&mut sb, 144, g.fdblocks);
    w64be(&mut sb, 152, 0); // frextents
    w64be(&mut sb, 160, 0); // uquotino
    w64be(&mut sb, 168, 0); // gquotino
    w16be(&mut sb, 176, 0); // qflags
    sb[178] = 0; // flags
    sb[179] = 0; // shared_vn
    w32be(&mut sb, 180, g.inoalignmt);
    w32be(&mut sb, 184, 0); // unit
    w32be(&mut sb, 188, 0); // width
    sb[192] = 0; // dirblklog
    if g.sectsize > 512 {
        sb[193] = g.sectsize.ilog2() as u8; // logsectlog
        w16be(&mut sb, 194, g.sectsize as u16); // logsectsize
        w32be(&mut sb, 196, g.sectsize); // logsunit
    } else {
        sb[193] = 0; // logsectlog
        w16be(&mut sb, 194, 0); // logsectsize
        w32be(&mut sb, 196, 1); // logsunit
    }
    w32be(&mut sb, 200, XFS_SB_FEATURES2_STD);
    w32be(&mut sb, 204, XFS_SB_FEATURES2_STD); // bad_features2
    w32be(&mut sb, 208, 0); // features_compat
    w32be(&mut sb, 212, XFS_SB_FEAT_RO_COMPAT_FINOBT); // features_ro_compat
    w32be(&mut sb, 216, XFS_SB_FEAT_INCOMPAT_FTYPE); // features_incompat
    w32be(&mut sb, 220, 0); // features_log_incompat
    // 224..228: sb_crc (LE)
    w32be(&mut sb, 228, 0); // spino_align
    w64be(&mut sb, 232, 0); // pquotino
    w64be(&mut sb, 240, 0); // lsn
    // 248..264: meta_uuid = 0
    stamp_crc32c(&mut sb, 224);
    sb
}

fn build_agf(
    g: &XfsGeometry,
    uuid: &[u8; 16],
    ag: u32,
    ag_len: u32,
    freeblks: u32,
    longest: u32,
) -> Vec<u8> {
    let mut agf = vec![0u8; g.sectsize as usize];
    w32be(&mut agf, 0, XFS_AGF_MAGIC);
    w32be(&mut agf, 4, 1); // versionnum
    w32be(&mut agf, 8, ag); // seqno
    w32be(&mut agf, 12, ag_len); // length
    w32be(&mut agf, 16, g.ag_hdr_blocks); // roots[BNO]
    w32be(&mut agf, 20, g.ag_hdr_blocks + 1); // roots[CNT]
    w32be(&mut agf, 24, 0); // roots[RMAP]
    w32be(&mut agf, 28, 1); // levels[BNO]
    w32be(&mut agf, 32, 1); // levels[CNT]
    w32be(&mut agf, 36, 0); // levels[RMAP]
    w32be(&mut agf, 40, 1); // flfirst
    w32be(&mut agf, 44, AGFL_INIT_COUNT); // fllast (1..=4 inclusive -> 4 blocks)
    w32be(&mut agf, 48, AGFL_INIT_COUNT); // flcount
    w32be(&mut agf, 52, freeblks);
    w32be(&mut agf, 56, longest);
    w32be(&mut agf, 60, 0); // btreeblks
    agf[64..80].copy_from_slice(uuid);
    // 80..208: spare64[16] = 0
    // 208..216: lsn = 0
    // 216..220: crc (LE)
    stamp_crc32c(&mut agf, 216);
    agf
}

fn build_agi(g: &XfsGeometry, uuid: &[u8; 16], ag: u32, ag_len: u32) -> Vec<u8> {
    let mut agi = vec![0u8; g.sectsize as usize];
    w32be(&mut agi, 0, XFS_AGI_MAGIC);
    w32be(&mut agi, 4, 1); // versionnum
    w32be(&mut agi, 8, ag); // seqno
    w32be(&mut agi, 12, ag_len); // length
    if ag == 0 {
        w32be(&mut agi, 16, INODES_PER_CHUNK); // count = 64
        w32be(&mut agi, 28, INODES_PER_CHUNK - 3); // freecount = 61
        w32be(&mut agi, 32, g.rootino as u32); // newino = rootino (AG-relative)
    } else {
        w32be(&mut agi, 16, 0);
        w32be(&mut agi, 28, 0);
        w32be(&mut agi, 32, u32::MAX); // NULLAGINO
    }
    w32be(&mut agi, 20, g.ag_hdr_blocks + 2); // root (IAB3)
    w32be(&mut agi, 24, 1); // level
    w32be(&mut agi, 36, u32::MAX); // dirino = NULLAGINO
    // unlinked[64] @ 40..296 = NULLAGINO (0xFFFF_FFFF)
    for i in 0..64 {
        w32be(&mut agi, 40 + i * 4, u32::MAX);
    }
    agi[296..312].copy_from_slice(uuid);
    // 312..316: crc (LE)
    // 316..320: pad32 = 0
    // 320..328: lsn = 0
    w32be(&mut agi, 328, g.ag_hdr_blocks + 3); // free_root (FIB3)
    w32be(&mut agi, 332, 1); // free_level
    // 336..340: iblocks = 0, 340..344: fblocks = 0
    stamp_crc32c(&mut agi, 312);
    agi
}

fn build_agfl(g: &XfsGeometry, uuid: &[u8; 16], ag: u32, agfl_start_bno: u32) -> Vec<u8> {
    let mut agfl = vec![0u8; g.sectsize as usize];
    w32be(&mut agfl, 0, XFS_AGFL_MAGIC);
    w32be(&mut agfl, 4, ag);
    agfl[8..24].copy_from_slice(uuid);
    // 24..32: lsn = 0
    // 32..36: crc (LE)
    let slots = (g.sectsize as usize - 36) / 4;
    for i in 0..slots {
        let val = if i >= 1 && i <= AGFL_INIT_COUNT as usize {
            agfl_start_bno + (i as u32 - 1)
        } else {
            u32::MAX
        };
        w32be(&mut agfl, 36 + i * 4, val);
    }
    stamp_crc32c(&mut agfl, 32);
    agfl
}

fn build_short_btree_block(
    g: &XfsGeometry,
    uuid: &[u8; 16],
    magic: u32,
    ag: u32,
    ag_bno: u32,
    records: &[u8],
    numrecs: u16,
) -> Vec<u8> {
    let mut blk = vec![0u8; g.blocksize as usize];
    w32be(&mut blk, 0, magic);
    w16be(&mut blk, 4, 0); // level = 0 (leaf)
    w16be(&mut blk, 6, numrecs);
    w32be(&mut blk, 8, u32::MAX); // leftsib = NULLAGBLOCK
    w32be(&mut blk, 12, u32::MAX); // rightsib = NULLAGBLOCK
    w64be(&mut blk, 16, g.fs_bno_to_daddr(ag, ag_bno)); // bno in 512B daddr units
    w64be(&mut blk, 24, 0); // lsn
    blk[32..48].copy_from_slice(uuid);
    w32be(&mut blk, 48, ag); // owner = agno
    // 52..56: crc (LE)
    blk[56..56 + records.len()].copy_from_slice(records);
    stamp_crc32c(&mut blk, 52);
    blk
}

fn build_root_inode_chunk(g: &XfsGeometry, uuid: &[u8; 16], sec: u32, nsec: u32) -> Vec<u8> {
    let chunk_bytes = (g.chunk_blocks * g.blocksize) as usize;
    let mut buf = vec![0u8; chunk_bytes];
    for idx in 0..INODES_PER_CHUNK {
        let off = (idx * INODE_SIZE) as usize;
        let ino = &mut buf[off..off + INODE_SIZE as usize];
        let inum = g.rootino + u64::from(idx);
        ino[0..2].copy_from_slice(b"IN");
        ino[4] = 3; // di_version = 3
        w32be(ino, 96, u32::MAX); // di_next_unlinked = NULLAGINO
        w64be(ino, 152, inum); // v3 di_ino
        ino[160..176].copy_from_slice(uuid); // v3 di_uuid

        match idx {
            0 => {
                // 根目录 inode (rootino): S_IFDIR | 0755, local shortform v3 dir
                w16be(ino, 2, 0o040755);
                ino[5] = 1; // XFS_DINODE_FMT_LOCAL
                w32be(ino, 16, 2); // nlink = 2 (. and ..)
                w32be(ino, 32, sec);
                w32be(ino, 36, nsec);
                w32be(ino, 40, sec);
                w32be(ino, 44, nsec);
                w32be(ino, 48, sec);
                w32be(ino, 52, nsec);
                w64be(ino, 56, 6); // di_size = 6 (sfdir3 hdr: count=0, i8count=0, parent.i4=rootino)
                ino[83] = 2; // di_aformat = XFS_DINODE_FMT_EXTENTS
                w64be(ino, 104, 2); // di_changecount
                w32be(ino, 144, sec);
                w32be(ino, 148, nsec);
                // Data fork @ 176: sfdir3 header
                ino[176] = 0; // count
                ino[177] = 0; // i8count
                w32be(ino, 178, g.rootino as u32); // parent.i4
            }
            1 | 2 => {
                // rbmino (idx=1) 与 rsumino (idx=2): 空内部实时元数据常规文件
                w16be(ino, 2, 0o100000); // S_IFREG
                ino[5] = 2; // XFS_DINODE_FMT_EXTENTS
                w32be(ino, 16, 1); // nlink = 1
                w32be(ino, 32, sec);
                w32be(ino, 36, nsec);
                w32be(ino, 40, sec);
                w32be(ino, 44, nsec);
                w32be(ino, 48, sec);
                w32be(ino, 52, nsec);
                ino[83] = 2; // di_aformat = EXTENTS
                if idx == 1 {
                    w16be(ino, 90, 0x0004); // XFS_DIFLAG_NEWRTBM
                }
                w64be(ino, 104, 2); // di_changecount
                w32be(ino, 144, sec);
                w32be(ino, 148, nsec);
            }
            _ => {
                // 空闲 inode：保留 v3 头部魔数、UUID、inumber 与 CRC
            }
        }
        stamp_crc32c(ino, 100);
    }
    buf
}

/// 构造干净的 XFS v2 日志 unmount 记录（适配 512B 与 4Kn 日志扇区大小）。
fn build_log_unmount_record(uuid: &[u8; 16], sectsize: u32) -> Vec<u8> {
    let total_len = if sectsize > 512 {
        sectsize as usize
    } else {
        1024usize
    };
    let data_len = (total_len - 512) as u32;
    let mut rec = vec![0u8; total_len];
    // Sector 0: xlog_rec_header
    w32be(&mut rec, 0, XLOG_HEADER_MAGIC);
    w32be(&mut rec, 4, 1); // h_cycle = 1
    w32be(&mut rec, 8, 2); // h_version = XLOG_VERSION_2
    w32be(&mut rec, 12, data_len); // h_len
    w64be(&mut rec, 16, 1u64 << 32); // h_lsn = (cycle=1, blk=0)
    w64be(&mut rec, 24, 1u64 << 32); // h_tail_lsn = (cycle=1, blk=0)
    // 32..36: h_crc (最后用 Castagnoli CRC32C 填入小端)
    w32be(&mut rec, 36, u32::MAX); // h_prev_block = -1
    w32be(&mut rec, 40, 1); // h_num_logops = 1
    // h_cycle_data[0] @ 44: 保存原 data sector 0 前 4 字节（XLOG_UNMOUNT_TRANS tid = 0xb0c0d0d0）
    w32be(&mut rec, 44, 0xB0C0_D0D0);
    w32be(&mut rec, 300, 1); // h_fmt = XLOG_FMT_LINUX_LE
    rec[304..320].copy_from_slice(uuid);
    w32be(&mut rec, 320, 32768); // h_size = 32 KiB

    // 数据区每个 512B 子扇区首 4 字节按 log v2 规范写入 h_cycle (1)
    let mut pos = 512usize;
    while pos < total_len {
        w32be(&mut rec, pos, 1);
        pos += 512;
    }
    w32be(&mut rec, 516, 8); // oh_len = 8
    rec[520] = 0xAA; // oh_clientid = XFS_LOG
    rec[521] = 0x20; // oh_flags = XLOG_UNMOUNT_TRANS
    // 524..532: XLOG_UNMOUNT_TYPE (0x556e LE -> [0x6e, 0x55, ...])
    rec[524] = 0x6E;
    rec[525] = 0x55;

    // 计算覆盖 header + data 的 CRC32C (offset 32, LE)
    stamp_crc32c(&mut rec, 32);
    rec
}

/// 格式化有界区域为标准 XFS v5 文件系统（crc=1, finobt=1, ftype=1）。
pub(crate) fn format_xfs(
    rw: &mut (impl Write + Seek),
    bytes: u64,
    sector_size: u32,
    label: &str,
    cluster: u32,
    cb: &mut impl FnMut(u64, u64) -> bool,
) -> Result<()> {
    ensure(
        label.len() <= 12 && !label.contains('\0'),
        "XFS 卷标最多 12 个 UTF-8 字节",
    )?;
    let mut raw_label = [0u8; 12];
    raw_label[..label.len()].copy_from_slice(label.as_bytes());

    let g = XfsGeometry::plan(bytes, sector_size, cluster)?;
    let uuid = *Uuid::new_v4().as_bytes();
    let (sec, nsec) = unix_now();
    let bs = u64::from(g.blocksize);
    let ss = u64::from(g.sectsize);
    let base_meta = g.ag_hdr_blocks + 4;

    // 为防止旧残留结构干扰 xfs_repair，先清空各 AG 元数据头区与整个内部日志区
    let log_phys_off = (u64::from(g.log_ag) * u64::from(g.agblocks) + u64::from(g.log_ag_bno)) * bs;
    let log_bytes = u64::from(g.logblocks) * bs;
    zero(rw, log_phys_off, log_bytes, &mut |a, b| {
        cb(a.saturating_mul(bytes / b.max(1)) / 2, bytes)
    })?;

    let sb_bytes = build_sb(&g, &uuid, &raw_label);

    for ag in 0..g.agcount {
        progress(
            cb,
            bytes / 2 + (bytes / 2) * u64::from(ag) / u64::from(g.agcount),
            bytes,
        )?;
        let ag_off = u64::from(ag) * u64::from(g.agblocks) * bs;
        let ag_len = g.ag_len(ag);

        // 清零本 AG 的头部元数据块与 AGFL 区域
        let clear_blocks = if ag == 0 {
            g.root_chunk_bno + g.chunk_blocks
        } else if ag == g.log_ag {
            base_meta
        } else {
            base_meta + AGFL_INIT_COUNT
        };
        zero(rw, ag_off, u64::from(clear_blocks) * bs, &mut |_, _| true)?;

        // 计算本 AG 的 AGFL 位置与空闲区段 [(start, count)]
        let (agfl_start, free_exts): (u32, Vec<(u32, u32)>) = if ag == 0 {
            let mut exts = Vec::new();
            let after_agfl = base_meta + AGFL_INIT_COUNT;
            if g.root_chunk_bno > after_agfl {
                exts.push((after_agfl, g.root_chunk_bno - after_agfl));
            }
            let after_root = g.root_chunk_bno + g.chunk_blocks;
            if ag_len > after_root {
                exts.push((after_root, ag_len - after_root));
            }
            (base_meta, exts)
        } else if ag == g.log_ag {
            let agfl_at = g.log_ag_bno + g.logblocks;
            let after_agfl = agfl_at + AGFL_INIT_COUNT;
            let mut exts = Vec::new();
            if ag_len > after_agfl {
                exts.push((after_agfl, ag_len - after_agfl));
            }
            (agfl_at, exts)
        } else {
            let after_agfl = base_meta + AGFL_INIT_COUNT;
            (base_meta, vec![(after_agfl, ag_len - after_agfl)])
        };

        let freeblks: u32 = free_exts.iter().map(|&(_, c)| c).sum();
        let longest: u32 = free_exts.iter().map(|&(_, c)| c).max().unwrap_or(0);

        // 1. 写入本 AG 的 4 个头扇区：SB, AGF, AGI, AGFL
        let agf_bytes = build_agf(&g, &uuid, ag, ag_len, freeblks, longest);
        let agi_bytes = build_agi(&g, &uuid, ag, ag_len);
        let agfl_bytes = build_agfl(&g, &uuid, ag, agfl_start);
        put(rw, ag_off, &sb_bytes)?;
        put(rw, ag_off + ss, &agf_bytes)?;
        put(rw, ag_off + 2 * ss, &agi_bytes)?;
        put(rw, ag_off + 3 * ss, &agfl_bytes)?;

        // 2. 写入 AB3B (按 startblock 升序) 与 AB3C (按 count, startblock 升序)
        let mut by_bno = free_exts.clone();
        by_bno.sort_unstable_by_key(|&(s, c)| (s, c));
        let mut rec_bno = Vec::with_capacity(by_bno.len() * 8);
        for &(s, c) in &by_bno {
            rec_bno.extend_from_slice(&s.to_be_bytes());
            rec_bno.extend_from_slice(&c.to_be_bytes());
        }
        let ab3b = build_short_btree_block(
            &g,
            &uuid,
            XFS_ABTB_CRC_MAGIC,
            ag,
            g.ag_hdr_blocks,
            &rec_bno,
            by_bno.len() as u16,
        );
        put(rw, ag_off + u64::from(g.ag_hdr_blocks) * bs, &ab3b)?;

        let mut by_cnt = free_exts;
        by_cnt.sort_unstable_by_key(|&(s, c)| (c, s));
        let mut rec_cnt = Vec::with_capacity(by_cnt.len() * 8);
        for &(s, c) in &by_cnt {
            rec_cnt.extend_from_slice(&s.to_be_bytes());
            rec_cnt.extend_from_slice(&c.to_be_bytes());
        }
        let ab3c = build_short_btree_block(
            &g,
            &uuid,
            XFS_ABTC_CRC_MAGIC,
            ag,
            g.ag_hdr_blocks + 1,
            &rec_cnt,
            by_cnt.len() as u16,
        );
        put(rw, ag_off + u64::from(g.ag_hdr_blocks + 1) * bs, &ab3c)?;

        // 3. 写入 IAB3 (inobt) 与 FIB3 (finobt)
        let (ino_recs, ino_numrecs): (Vec<u8>, u16) = if ag == 0 {
            let mut r = Vec::with_capacity(16);
            r.extend_from_slice(&(g.rootino as u32).to_be_bytes()); // startino (AG-relative)
            r.extend_from_slice(&(INODES_PER_CHUNK - 3).to_be_bytes()); // freecount = 61
            // bit 0..=2 已分配 (root, rbm, rsum)，其余 61 位空闲 (1)
            r.extend_from_slice(&0xFFFF_FFFF_FFFF_FFF8u64.to_be_bytes());
            (r, 1)
        } else {
            (Vec::new(), 0)
        };
        let iab3 = build_short_btree_block(
            &g,
            &uuid,
            XFS_IBT_CRC_MAGIC,
            ag,
            g.ag_hdr_blocks + 2,
            &ino_recs,
            ino_numrecs,
        );
        let fib3 = build_short_btree_block(
            &g,
            &uuid,
            XFS_FIBT_CRC_MAGIC,
            ag,
            g.ag_hdr_blocks + 3,
            &ino_recs,
            ino_numrecs,
        );
        put(rw, ag_off + u64::from(g.ag_hdr_blocks + 2) * bs, &iab3)?;
        put(rw, ag_off + u64::from(g.ag_hdr_blocks + 3) * bs, &fib3)?;

        // 4. AG0 写入根 inode chunk (64 个 v3 inode)
        if ag == 0 {
            let chunk = build_root_inode_chunk(&g, &uuid, sec, nsec);
            put(rw, ag_off + u64::from(g.root_chunk_bno) * bs, &chunk)?;
        }
    }

    // 5. 写入干净内部日志 unmount record
    let log_rec = build_log_unmount_record(&uuid, g.sectsize);
    put(rw, log_phys_off, &log_rec)?;

    progress(cb, bytes, bytes)
}
