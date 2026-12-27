//! List a caller-selected regular image file. No files are exported.
use std::{env, fs::File, io, sync::atomic::AtomicBool};
use volumes::{preview, scan, ScanOptions};

fn main() -> io::Result<()> {
    let opt = ScanOptions {
        include_deleted: true,
        ..ScanOptions::default()
    };
    let stop = AtomicBool::new(false);
    for path in env::args_os().skip(1) {
        let mut f = File::open(&path)?;
        if !f.metadata()?.is_file() {
            return Err(io::Error::other("仅接受普通镜像文件"));
        }
        let len = f.metadata()?.len();
        match volumes::allocation(&mut f, 0, len, 64, &stop) {
            Ok(a) => println!(
                "  retained={} free={} spans={} {:?}",
                a.used_bytes,
                a.free_bytes,
                a.ranges.len(),
                a.warnings
            ),
            Err(e) => println!("  allocation error: {e}"),
        }
        let result = scan(&mut f, 0, len, &opt, &stop);
        match result {
            Ok(c) => {
                println!(
                    "  {:?} {} · {} · {} · {} rows, truncated={} {:?}",
                    path,
                    c.info.fs,
                    c.info.label,
                    c.info.bytes,
                    c.entries.len(),
                    c.truncated,
                    c.warnings
                );
                for e in c.entries.iter().take(50) {
                    let hex = if e.readable() {
                        match preview(&mut f, e, 12, &stop) {
                            Ok(v) => v.iter().map(|b| format!("{b:02x}")).collect::<String>(),
                            Err(e) => format!("{e}"),
                        }
                    } else {
                        String::new()
                    };
                    println!(
                        "{} {} {:9} {} {:?} {} {} {}",
                        if e.deleted { "D" } else { " " },
                        if e.is_dir { "d" } else { "-" },
                        e.size,
                        e.path,
                        e.offset,
                        e.modified,
                        e.note,
                        hex
                    );
                }
            }
            Err(e) => println!("{:?}: {e}", path),
        }
    }
    Ok(())
}
