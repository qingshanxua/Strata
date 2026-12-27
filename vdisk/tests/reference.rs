//! Optional public synthetic fixtures (fox-it/dissect.volume, see README).
use std::{
    io::{self, Read},
    path::PathBuf,
};
use vdisk::{lvm_volumes, open_lvm, raid, Disk, RaidLevel};

fn sample(name: &str) -> Disk {
    let path = PathBuf::from(
        std::env::var_os("VDISK_VOLUME_FIXTURES").expect("supply extracted reference directory"),
    );
    Disk::open(path.join(format!("{name}.bin"))).unwrap()
}

#[test]
#[ignore = "requires optional independent reference images"]
fn lvm2_volume() -> io::Result<()> {
    let mut pvs = vec![sample("lvm")];
    let list = lvm_volumes(&mut pvs)?;
    assert_eq!(list.len(), 1);
    assert_eq!(&list[0].name, "vg_test/lv_test");
    assert!(list[0].available);
    let mut disk = open_lvm(pvs, "vg_test/lv_test")?;
    assert_eq!(disk.len(), 4 * 1024 * 1024);
    let mut data = Vec::new();
    disk.read_to_end(&mut data)?;
    assert_eq!(&data[..1024], &[0xde, 0xad, 0xbe, 0xef].repeat(256));
    let mut original = sample("lvm").slice(1024 * 1024, 4 * 1024 * 1024)?;
    let mut expected = Vec::new();
    original.read_to_end(&mut expected)?;
    assert!(data == expected);
    Ok(())
}

#[test]
#[ignore = "requires optional independent reference images"]
fn linux_lvm_mirror_and_thin() -> io::Result<()> {
    let mut thin = vec![sample("lvm-thin")];
    let list = lvm_volumes(&mut thin)?;
    assert_eq!(list.len(), 3);
    assert_eq!(list.iter().filter(|d| d.available).count(), 2, "{list:?}");
    let mut full = vec![sample("lvm-mirror-1"), sample("lvm-mirror-2")];
    let replicas = lvm_volumes(&mut full)?;
    assert_eq!(replicas.len(), 1);
    assert!(replicas[0].available, "{replicas:?}");
    for mut disk in [
        open_lvm(thin, "lvm-thin/lv-1")?,
        open_lvm(vec![sample("lvm-thin")], "lvm-thin/lv-2")?,
        open_lvm(full, "lvm-mirror/mirrormirror")?,
        open_lvm(vec![sample("lvm-mirror-2")], "lvm-mirror/mirrormirror")?,
    ] {
        assert_eq!(disk.len(), 4 * 1024 * 1024);
        let mut data = Vec::new();
        disk.read_to_end(&mut data)?;
        for i in 1..=512u16 {
            let offset = (i as usize - 1) * 4096;
            assert!(
                &data[offset..offset + 4096] == i.to_le_bytes().repeat(2048),
                "{} block {}",
                disk.description(),
                i
            );
        }
        assert!(data[2 * 1024 * 1024..].iter().all(|v| *v == 0));
    }
    Ok(())
}

#[test]
#[ignore = "requires optional independent reference images"]
fn linux_md_dual_loss() -> io::Result<()> {
    let slots = || {
        (0..4)
            .map(|i| sample(&format!("md-raid6-{}", i + 1)))
            .collect::<Vec<_>>()
    };
    let mut healthy = raid(
        slots().into_iter().map(Some).collect(),
        RaidLevel::Raid6LeftSymmetric,
        524288,
        2097152,
    )?;
    let mut data = Vec::new();
    healthy.read_to_end(&mut data)?;
    let mut selected = vec![sample("md-raid6-4"), sample("md-raid6-1")];
    let cfg = vdisk::detect_md(&mut selected)?;
    assert_eq!(cfg.order, vec![Some(1), None, None, Some(0)]);
    assert_eq!(cfg.stripe_bytes, 524288);
    assert_eq!(cfg.offset_bytes, 2097152);
    assert_eq!(cfg.level, RaidLevel::Raid6LeftSymmetric);
    let mut recovered = Vec::new();
    vdisk::open_md(selected)?.read_to_end(&mut recovered)?;
    assert!(recovered == data);
    for i in 1..=512u16 {
        let offset = (i as usize - 1) * 4096;
        assert!(
            &data[offset..offset + 4096] == i.to_le_bytes().repeat(2048),
            "reference block {i}"
        );
    }
    for i in 0..4 {
        for j in i + 1..4 {
            let members = slots()
                .into_iter()
                .enumerate()
                .map(|(k, d)| (![i, j].contains(&k)).then_some(d))
                .collect();
            let mut array = raid(members, RaidLevel::Raid6LeftSymmetric, 524288, 2097152)?;
            let mut got = Vec::new();
            array.read_to_end(&mut got)?;
            if let Some(at) = data.iter().zip(&got).position(|(a, b)| a != b) {
                panic!("md mismatch for pair ({i},{j}) at {at}");
            }
            assert_eq!(got.len(), data.len());
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires optional independent reference images"]
fn linux_md_parity_check() -> io::Result<()> {
    let mut slots = (1..=4)
        .map(|i| Some(sample(&format!("md-raid6-{i}"))))
        .collect::<Vec<_>>();
    let report = vdisk::verify_raid(
        &mut slots,
        RaidLevel::Raid6LeftSymmetric,
        524288,
        2097152,
        1,
        |_, _| true,
    )?;
    assert_eq!(report.mismatched_rows, 0);
    assert_eq!(report.first_mismatch, None);
    assert_eq!(report.checked_bytes, 4 * 2097152);
    slots.reverse();
    let guesses = vdisk::guess_raid(
        &mut slots,
        RaidLevel::Raid6LeftSymmetric,
        2097152,
        1,
        |_, _| true,
    )?;
    let best = guesses
        .first()
        .expect("the data alone should identify the known md layout");
    assert_eq!(best.order, vec![3, 2, 1, 0]);
    assert_eq!(best.stripe_bytes, 524288);
    assert_eq!(best.tied, 1);
    assert_eq!(best.tested, 288);
    assert!(best.evidence.contains("18/18"));
    Ok(())
}
