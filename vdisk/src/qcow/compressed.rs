//! QCOW2 v3, raw DEFLATE. A 4096-byte guest cluster keeps all dictionary
//! distances within the small inflate window used by QEMU. Every packed record
//! stays inside one host cluster. Refcounts include each such record separately.
//! Only one refcount page and one L2 table need to be retained at a time.
use super::*;
use flate2::{Compress, Compression, FlushCompress, Status};
use std::fs::File;

const BITS: u32 = 12;
const C: u64 = 1 << BITS;
const SLOTS: u64 = C / 8;
const REFS: u64 = C / 2;
const SHIFT: u32 = 62 - (BITS - 8);

struct Allocation {
    next: u64,    // next unassigned physical cluster number
    current: u64, // currently buffered refcount page number
    page_at: u64, // physical location of this page, in bytes
    max_pages: u64,
    refs: Box<[u8; C as usize]>,
}

impl Allocation {
    fn new(file: &mut File, initial: u64, max_pages: u64) -> io::Result<Self> {
        // The contiguous header, reference directory, and L1 table precede
        // enough refcount blocks to describe themselves as well.
        let pages = initial.div_ceil(REFS - 1);
        ensure(pages != 0 && pages <= max_pages, "QCOW2 压缩目录空间不足")?;
        let next = initial + pages;
        let mut this = Self {
            next,
            current: 0,
            page_at: 0,
            max_pages,
            refs: Box::new([0; C as usize]),
        };
        for index in 0..pages {
            this.current = index;
            this.page_at = (initial + index) * C;
            put_file(file, C + index * 8, &this.page_at.to_be_bytes())?;
            let assigned = (next - index * REFS).min(REFS);
            for (slot, v) in this.refs.chunks_exact_mut(2).enumerate() {
                v[1] = u8::from((slot as u64) < assigned);
            }
            if index + 1 != pages {
                this.flush(file)?
            }
        }
        file.set_len(next * C)?;
        Ok(this)
    }
    fn flush(&self, file: &mut File) -> io::Result<()> {
        put_file(file, self.page_at, self.refs.as_slice())
    }
    fn allocate(&mut self, file: &mut File) -> io::Result<u64> {
        if self.next % REFS == 0 {
            self.flush(file)?;
            self.current += 1;
            ensure(self.current < self.max_pages, "QCOW2 压缩引用表空间不足")?;
            self.page_at = self.next * C;
            put_file(file, C + self.current * 8, &self.page_at.to_be_bytes())?;
            self.refs.fill(0);
            self.refs[1] = 1; // this page also has a reference to itself
            self.next += 1;
        }
        let address = self.next * C;
        self.references(address, 1)?;
        self.next += 1;
        Ok(address)
    }
    fn references(&mut self, address: u64, add: u16) -> io::Result<()> {
        let cluster = address / C;
        ensure(cluster / REFS == self.current, "QCOW2 共享簇超出当前引用页")?;
        let slot = (cluster % REFS) as usize * 2;
        let count = be16(self.refs.as_slice(), slot)
            .checked_add(add)
            .ok_or_else(|| bad("QCOW2 共享计数过多"))?;
        b16(self.refs.as_mut_slice(), slot, count);
        Ok(())
    }
}

struct PackedWriter {
    alloc: Allocation,
    l1: u64,
    l2: u64,
    group: Option<u64>,
    table: Box<[u8; C as usize]>,
    compressor: Compress,
    stream: Box<[u8; C as usize]>,
    host: u64,
    used: u64,
}

impl PackedWriter {
    fn emit(&mut self, f: &mut File, index: u64, plain: &[u8]) -> io::Result<()> {
        let id = index / SLOTS;
        if self.group != Some(id) {
            if self.group.is_some() {
                put_file(f, self.l2, self.table.as_slice())?
            }
            self.table.fill(0);
            self.l2 = self.alloc.allocate(f)?;
            put_file(f, self.l1 + id * 8, &(COPIED | self.l2).to_be_bytes())?;
            self.group = Some(id);
        }
        self.compressor.reset();
        let status = self
            .compressor
            .compress(plain, self.stream.as_mut_slice(), FlushCompress::Finish)
            .map_err(|_| bad("QCOW2 压缩失败"))?;
        let n = self.compressor.total_out();
        let entry = if status == Status::StreamEnd && n > 0 && n < C {
            ensure(self.compressor.total_in() == C, "QCOW2 压缩输入不完整")?;
            if self.used + n > C || self.host / (C * REFS) != self.alloc.current {
                self.host = self.alloc.allocate(f)?;
                self.used = 0;
            } else {
                self.alloc.references(self.host, 1)?;
            }
            let at = self.host + self.used;
            let extra = (at % 512 + n - 1) / 512;
            self.used += n;
            put_file(f, at, &self.stream[..n as usize])?;
            COMPRESSED | (extra << SHIFT) | at
        } else {
            let at = self.alloc.allocate(f)?;
            put_file(f, at, plain)?;
            COPIED | at
        };
        b64(
            self.table.as_mut_slice(),
            (index % SLOTS) as usize * 8,
            entry,
        );
        Ok(())
    }
}

pub(super) fn write(job: &mut Job<'_>) -> io::Result<()> {
    ensure(job.len <= 4 * TIB, "DEFLATE 压缩 QCOW2 上限为 4 TiB")?;
    let guests = job.len.div_ceil(C);
    let groups = guests.div_ceil(SLOTS);
    let l1_pages = groups.div_ceil(SLOTS);
    let mut directory = 1;
    loop {
        // Upper bound includes a completely incompressible guest.
        let worst = 1 + directory + l1_pages + groups + guests;
        let required = worst.div_ceil(REFS - 1).div_ceil(SLOTS);
        if required <= directory {
            break;
        }
        directory = required;
    }
    ensure(directory * C <= 8 * MIB, "压缩 QCOW2 所需的引用表过大")?;
    let l1 = (1 + directory) * C;
    let mut writer = PackedWriter {
        alloc: Allocation::new(job.out, 1 + directory + l1_pages, directory * SLOTS)?,
        l1,
        l2: 0,
        group: None,
        table: Box::new([0; C as usize]),
        host: 0,
        used: C,
        compressor: Compress::new(Compression::new(5), false),
        stream: Box::new([0; C as usize]),
    };
    job.blocks(MIB, |f, b, buf| {
        for (i, chunk) in buf.chunks_exact(C as usize).enumerate() {
            if !zeros(chunk) {
                writer.emit(f, b * (MIB / C) + i as u64, chunk)?
            }
        }
        Ok(())
    })?;
    if writer.group.is_some() {
        put_file(job.out, writer.l2, writer.table.as_slice())?
    }
    writer.alloc.flush(job.out)?;
    job.out.set_len(writer.alloc.next * C)?;
    write_header(job, BITS, groups, l1, directory)
}
