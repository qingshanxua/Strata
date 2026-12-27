//! QEMU test data generator. Only new regular files under an empty directory.
//! cargo run --release --example firmware_samples -- marker.efi samples [OVMF_VARS_4M.fd]
use anyhow::{Result, ensure};
use layout::{Disk, Scheme};
use std::{
    env, fs,
    io::{Seek, SeekFrom, Write},
    path::Path,
};
use strata::{
    edit::{self, Edit},
    flow::*,
    legacy::{self, Style},
    machine::{self, Platform},
    media::{Media, Stamp},
    pe,
};

const MIB: u64 = 1 << 20;
fn create_bios(root: &Path, m: &Meter) -> Result<()> {
    let input = root.join("bios-source.img");
    let len = 4 * MIB;
    new_file(&input, |w| {
        w.set_len(len)?;
        let mut d = Disk::new(len, 512, Scheme::Mbr)?;
        let id = d.add(2048, 2880, "01", "")?;
        d.save(w)?;
        d.format(w, id, "FAT12", "QEMU", |_, _| true)?;
        d.save(w)?;
        // A synthetic VBR with a preserved BPB. It is loaded by SeaBIOS
        // directly for FDD or through the application's 440 byte bootstrap.
        let mut vbr = read_at(w, MIB, 512)?;
        vbr[..3].copy_from_slice(&[0xeb, 98, 0x90]);
        let mut msg = vec![0xba, 0xe9, 0x00];
        for b in b"STRATA-BIOS-OK" {
            msg.extend_from_slice(&[0xb0, *b, 0xee]);
        }
        msg.extend_from_slice(&[0xba, 0xf4, 0x00, 0xb8, 0x21, 0x00, 0xef, 0xf4, 0xeb, 0xfd]);
        vbr[100..100 + msg.len()].copy_from_slice(&msg);
        w.seek(SeekFrom::Start(MIB))?;
        w.write_all(&vbr)?;
        Ok(())
    })?;
    let source = Media::image(&input, None, None, m)?;
    for (kind, filename) in [
        (Style::Floppy, "fdd.img"),
        (Style::Zip, "zip.img"),
        (Style::Disk, "hdd.img"),
    ] {
        legacy::wrap(
            &source,
            source.range(Some(0))?,
            &root.join(filename),
            kind,
            None,
            m,
        )?;
    }
    let disk = Media::image(&root.join("hdd.img"), None, None, m)?;
    edit::apply(&disk, &root.join("rebuilt.img"), &[Edit::Bootstrap], m)?;
    Ok(())
}
fn create_uefi(root: &Path, marker: &Path, m: &Meter) -> Result<()> {
    let base = root.join("empty-gpt.img");
    edit::initialize(&base, 96 * MIB, 512, Scheme::Gpt, 0, "", m)?;
    let gpt = Media::image(&base, None, None, m)?;
    let disk = root.join("esp.img");
    edit::apply(
        &gpt,
        &disk,
        &[
            Edit::System(2048, 64 * MIB / 512),
            Edit::MkDir(1, "/EFI".into()),
            Edit::MkDir(1, "/EFI/BOOT".into()),
            Edit::Import(1, "/EFI/BOOT/BOOTX64.EFI".into(), Stamp::capture(marker)?),
        ],
        m,
    )?;
    let src = Media::image(&disk, None, None, m)?;
    ensure!(src.areas.len() == 2, "ESP / MSR mismatch");
    for platform in [Platform::VirtualBox, Platform::Vmware, Platform::HyperV] {
        let plan = machine::Plan {
            platform,
            uefi: true,
            windows: false,
            ram_mib: 512,
            cpus: 1,
        };
        machine::export(&src, root, &plan, m)?;
    }
    for fmt in [vdisk::Format::VhdDynamic, vdisk::Format::Qcow2] {
        strata::media::convert(
            &src,
            &root.join(format!("uefi.{}", fmt.extension())),
            fmt,
            m,
        )?;
    }
    // Marker values below test only the media writer and EFI fallback path.
    // These are deliberately not Windows, BCD, or WIM distributions.
    let folder = root.join("Media");
    for name in ["EFI/BOOT", "EFI/Microsoft/Boot", "Boot", "sources"] {
        fs::create_dir_all(folder.join(name))?;
    }
    save(&folder.join("EFI/BOOT/BOOTX64.EFI"), &fs::read(marker)?)?;
    save(&folder.join("EFI/Microsoft/Boot/BCD"), b"regf-fixture")?;
    save(&folder.join("Boot/boot.sdi"), b"$SDI-fixture")?;
    save(&folder.join("sources/boot.wim"), b"MSWIM\0\0\0fixture")?;
    let apps = pe::Tools {
        gui: env::current_exe()?,
        cli: None,
    };
    pe::build(&folder, &root.join("uefi-media.img"), 128 * MIB, &apps, m)?;
    Ok(())
}
fn selections(root: &Path, marker: &Path, vars: &Path, m: &Meter) -> Result<()> {
    use strata::firmware::Menu;
    let disk = Media::image(&root.join("esp.img"), None, None, m)?;
    let mut edits = vec![Edit::Delete(1, "/EFI/BOOT/BOOTX64.EFI".into())];
    for (file, value) in [("ONE.EFI", b"A1"), ("TWO.EFI", b"B2")] {
        let mut app = fs::read(marker)?;
        let needle = b"STRATA-UEFI-OK";
        let end = app
            .windows(needle.len())
            .position(|k| k == needle)
            .ok_or_else(|| anyhow::anyhow!("missing test marker"))?
            + needle.len();
        app[end - 2..end].copy_from_slice(value);
        let p = root.join(file);
        save(&p, &app)?;
        edits.push(Edit::Import(
            1,
            format!("/EFI/BOOT/{file}"),
            Stamp::capture(p)?,
        ));
    }
    let path = root.join("selection.img");
    edit::apply(&disk, &path, &edits, m)?;
    let media = Media::image(&path, None, None, m)?;
    let mut plan = Menu::read(vars)?;
    let a = plan.add(&media, 1, "/EFI/BOOT/ONE.EFI", "Primary", m)?;
    let b = plan.add(&media, 1, "/EFI/BOOT/TWO.EFI", "Secondary", m)?;
    plan.order = vec![a, b];
    plan.next = None;
    plan.timeout = Some(0);
    let first = root.join("priority.fd");
    let mut plan = plan.save_as(vars, &first)?;
    plan.rename(b, "第二项")?;
    plan.next = Some(b);
    let second = root.join("once.fd");
    let mut plan = plan.save_as(&first, &second)?;
    plan.next = None;
    plan.order.swap(0, 1);
    let third = root.join("reverse.fd");
    let mut plan = plan.save_as(&second, &third)?;
    plan.remove(b)?;
    plan.save_as(&third, &root.join("remove.fd"))?;
    Ok(())
}
fn main() -> Result<()> {
    let args = env::args_os().skip(1).collect::<Vec<_>>();
    ensure!(
        (2..=3).contains(&args.len()),
        "marker.efi output-directory [VARS]"
    );
    let marker = Path::new(&args[0]);
    let root = Path::new(&args[1]);
    ensure!(
        marker.is_file() && root.is_dir() && fs::read_dir(root)?.next().is_none(),
        "Please supply a test EFI file and an empty directory"
    );
    let m = Meter::default();
    create_bios(root, &m)?;
    create_uefi(root, marker, &m)?;
    if let Some(vars) = args.get(2) {
        selections(root, marker, Path::new(vars), &m)?;
    }
    println!("Samples ready for tests/qemu-boot.py");
    Ok(())
}
