//! Small checked operations for on-disk fields and bounded I/O.
use std::fs::File;
use std::io::{self, ErrorKind, Seek, SeekFrom, Write};

pub(crate) const KIB: u64 = 1024;
pub(crate) const MIB: u64 = 1024 * KIB;
pub(crate) const GIB: u64 = 1024 * MIB;
pub(crate) const TIB: u64 = 1024 * GIB;

pub(crate) fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, msg.into())
}
pub(crate) fn arg(msg: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, msg.into())
}
pub(crate) fn unsupported(msg: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::Unsupported, msg.into())
}
pub(crate) fn ensure(test: bool, msg: &str) -> io::Result<()> {
    if test {
        Ok(())
    } else {
        Err(bad(msg))
    }
}
pub(crate) fn plus(a: u64, b: u64) -> io::Result<u64> {
    a.checked_add(b).ok_or_else(|| bad("镜像偏移超出范围"))
}
pub(crate) fn times(a: u64, b: u64) -> io::Result<u64> {
    a.checked_mul(b).ok_or_else(|| bad("镜像长度超出范围"))
}
pub(crate) fn round(n: u64, unit: u64) -> io::Result<u64> {
    if unit == 0 {
        return Err(bad("无效的对齐尺寸"));
    }
    times(n.div_ceil(unit), unit)
}
pub(crate) fn range(start: u64, count: u64, end: u64) -> io::Result<()> {
    ensure(
        start <= end && count <= end - start,
        "镜像区段越界或文件已截断",
    )
}
pub(crate) fn put_file(file: &mut File, at: u64, data: &[u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(at))?;
    file.write_all(data)
}
macro_rules! number {
    ($read:ident, $write:ident, $type:ty, $from:ident, $to:ident) => {
        #[inline]
        pub(crate) fn $read(buf: &[u8], i: usize) -> $type {
            const SIZE: usize = std::mem::size_of::<$type>();
            <$type>::$from(buf[i..i + SIZE].try_into().unwrap())
        }
        #[inline]
        pub(crate) fn $write(buf: &mut [u8], i: usize, val: $type) {
            const SIZE: usize = std::mem::size_of::<$type>();
            buf[i..i + SIZE].copy_from_slice(&val.$to())
        }
    };
}
number!(le16, p16, u16, from_le_bytes, to_le_bytes);
number!(le32, p32, u32, from_le_bytes, to_le_bytes);
number!(le64, p64, u64, from_le_bytes, to_le_bytes);
number!(be16, b16, u16, from_be_bytes, to_be_bytes);
number!(be32, b32, u32, from_be_bytes, to_be_bytes);
number!(be64, b64, u64, from_be_bytes, to_be_bytes);

pub(crate) fn bytes(buf: &mut [u8], at: usize, data: &[u8]) {
    buf[at..at + data.len()].copy_from_slice(data)
}
pub(crate) fn id() -> [u8; 16] {
    *uuid::Uuid::new_v4().as_bytes()
}
pub(crate) fn crc32c(buf: &[u8]) -> u32 {
    let mut reg = !0u32;
    for &b in buf {
        reg ^= u32::from(b);
        for _ in 0..8 {
            reg = (reg >> 1) ^ (0x82f63b78 & 0u32.wrapping_sub(reg & 1));
        }
    }
    !reg
}
pub(crate) fn zeros(data: &[u8]) -> bool {
    // Slice comparisons let the compiler use the host's vectorised memcmp.
    const ZERO: [u8; 4096] = [0; 4096];
    data.chunks(4096).all(|s| s == &ZERO[..s.len()])
}
