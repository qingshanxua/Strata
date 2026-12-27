//! Only self-generated regular files. Cross-check the reference with raw data.
use anyhow::Result;
use std::fs;
use std::io::{Read, Seek};
use strata::{
    flow::Meter,
    media::{Media, Stamp},
    vault::{self, Level, Settings},
};
const M: usize = 1 << 20;

#[test]
fn compressed_base_or_raw_produces_identical_deltas() -> Result<()> {
    let m = Meter::default();
    let tmp = tempfile::tempdir()?;
    let path = |n: &str| tmp.path().join(n);
    let mut data = vec![0; 4 * M];
    data[0x5000..M + 510].fill(0xa3);
    data[2 * M..3 * M].fill(0x7d);
    let base = path("完整.img");
    fs::write(&base, &data)?;
    let target = path("完整.sdi");
    let d = Media::image(&base, None, None, &m)?;
    let (full, _) = vault::create(
        &d,
        &d.range(None)?,
        &target,
        &Settings {
            level: Level::Dense,
            ..Settings::default()
        },
        &m,
    )?;
    assert!(full.saved < 100000 && full.packed > 0);
    data[2 * M..3 * M].fill(0x7e);
    data[3 * M..4 * M].fill(0xd7);
    let newer = path("修改.img");
    fs::write(&newer, &data)?;
    let d = Media::image(&newer, None, None, &m)?;
    for (i, p) in [&target, &base].into_iter().enumerate() {
        let out = path(&format!("delta{i}.sdi"));
        let opt = Settings {
            base: Some(Stamp::capture(p)?),
            allocated: false,
            level: Level::Store,
        };
        let (info, _) = vault::create(&d, &d.range(None)?, &out, &opt, &m)?;
        assert_eq!(info.inherited, 2);
        assert_eq!(info.packed, 0);
        assert!(Media::image(&out, None, None, &m).is_err());
        assert!(Media::image(&out, None, Some(&newer), &m).is_err());
        for actual in [&base, &target] {
            let delta = Media::image(&out, None, Some(actual), &m)?;
            let mut reader = delta.source.sdi(&m)?;
            assert_eq!(reader.verify(&m)?, info.sha256);
            reader.rewind()?;
            let mut back = Vec::new();
            reader.read_to_end(&mut back)?;
            assert!(back == data);
        }
        assert!(vault::create(&d, &d.range(None)?, &out, &opt, &m).is_err());
    }
    assert!(fs::read(path("delta0.sdi"))? == fs::read(path("delta1.sdi"))?);
    let mut damaged = fs::read(&target)?;
    let i = damaged.len() - 3;
    damaged[i] ^= 0x31;
    fs::write(&target, damaged)?;
    for base in [target, path("delta0.sdi")] {
        let opt = Settings {
            base: Some(Stamp::capture(base)?),
            ..Settings::default()
        };
        assert!(vault::create(&d, &d.range(None)?, &path("never.sdi"), &opt, &m).is_err());
        assert!(!path("never.sdi").exists());
    }
    Ok(())
}
