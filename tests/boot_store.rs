//! Small synthetic menu. No system boot database is opened by these tests.
use anyhow::Result;
use std::{fs, path::PathBuf};
use strata::bcd::{self, Changes};
const A: &str = "{aaaaaaaa-1111-4111-8111-aaaaaaaaaaaa}";
const B: &str = "{bbbbbbbb-2222-4222-8222-bbbbbbbbbbbb}";
const M: &str = "{9dea862c-5cdd-4e70-acc1-f32b344d4795}";
fn set(v: &mut [u8], off: usize, n: u32) {
    v[off..off + 4].copy_from_slice(&n.to_le_bytes())
}
fn wide(s: &str) -> Vec<u8> {
    s.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}
struct Builder(Vec<u8>);
impl Builder {
    fn cell(&mut self, v: &[u8]) -> u32 {
        let pos = self.0.len();
        let len = (v.len() + 4).next_multiple_of(8);
        self.0.resize(pos + len, 0);
        set(&mut self.0, pos, (-(len as i32)) as u32);
        self.0[pos + 4..pos + 4 + v.len()].copy_from_slice(v);
        (pos - 4096) as u32
    }
    fn node(&mut self, name: &str, children: &[u32], value: Option<(u32, Vec<u8>)>) -> u32 {
        let mut n = vec![0; 76];
        n[..2].copy_from_slice(b"nk");
        n[2] = 32;
        n[72] = name.len() as u8;
        n.extend(name.as_bytes());
        if !children.is_empty() {
            let mut list = vec![b'l', b'i', children.len() as u8, 0];
            for &id in children {
                list.extend(id.to_le_bytes())
            }
            set(&mut n, 20, children.len() as u32);
            set(&mut n, 28, self.cell(&list))
        }
        if let Some((kind, value)) = value {
            let mut vk = vec![0; 20];
            vk[..2].copy_from_slice(b"vk");
            vk[2] = 7;
            vk[16] = 1;
            vk.extend(b"Element");
            set(&mut vk, 12, kind);
            let len = value.len() as u32;
            if len <= 4 {
                set(&mut vk, 4, len | 0x80000000);
                vk[8..8 + len as usize].copy_from_slice(&value)
            } else {
                set(&mut vk, 4, len);
                set(&mut vk, 8, self.cell(&value))
            }
            let value = self.cell(&vk);
            set(&mut n, 36, 1);
            set(&mut n, 40, self.cell(&value.to_le_bytes()));
        }
        let id = self.cell(&n);
        for kid in children {
            set(&mut self.0, 4096 + *kid as usize + 4 + 16, id)
        }
        id
    }
    fn object(&mut self, id: &str, options: Vec<(&str, u32, Vec<u8>)>) -> u32 {
        let kids = options
            .into_iter()
            .map(|(tag, kind, data)| self.node(tag, &[], Some((kind, data))))
            .collect::<Vec<_>>();
        let inner = self.node("Elements", &kids, None);
        self.node(id, &[inner], None)
    }
}
fn fixture() -> Vec<u8> {
    let mut b = Builder(vec![0; 4096 + 32]);
    let a = b.object(
        A,
        vec![
            ("12000004", 1, wide("Windows First")),
            ("12000002", 1, wide(r"\boot\winload.efi")),
            ("11000001", 3, wide(r"\Strata\system.vhdx")),
        ],
    );
    let second = b.object(
        B,
        vec![("12000004", 1, wide("工具盘")), ("26000022", 3, vec![1])],
    );
    let m = b.object(
        M,
        vec![
            ("23000003", 1, wide(A)),
            ("25000004", 3, vec![30]),
            ("24000001", 7, wide(&format!("{A}\0{B}\0"))),
        ],
    );
    let objects = b.node("Objects", &[a, second, m], None);
    let root = b.node("BCD", &[objects], None);
    let mut v = b.0;
    let end = v.len();
    v.resize((end + 16).next_multiple_of(4096), 0);
    let limit = v.len() as u32;
    v[..4].copy_from_slice(b"regf");
    v[4096..4100].copy_from_slice(b"hbin");
    for (offset, n) in [
        (4, 1),
        (8, 1),
        (20, 1),
        (24, 5),
        (32, 1),
        (36, root),
        (40, limit - 4096),
        (44, 1),
        (4104, limit - 4096),
        (end, limit - end as u32),
    ] {
        set(&mut v, offset, n)
    }
    let checksum = v[..508]
        .as_chunks::<4>()
        .0
        .iter()
        .fold(0, |n, &c| n ^ u32::from_le_bytes(c));
    set(&mut v, 508, checksum);
    v
}
#[test]
fn menu_roundtrip_and_reject_stale_or_invalid() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let a = tmp.path().join("start.bcd");
    let b = tmp.path().join("menu.bcd");
    let never = tmp.path().join("skip.bcd");
    let orig = fixture();
    fs::write(&a, &orig)?;
    let old = bcd::read(&a)?;
    assert_eq!(
        old.item(A).unwrap().image_hint.as_deref(),
        Some(r"\Strata\system.vhdx")
    );
    assert!(old.item(B).unwrap().winpe);
    let edit = Changes {
        timeout: Some(9),
        default: Some(B.into()),
        order: Some(vec![B.into(), A.into()]),
        rename: Some((A.into(), "系统".into())),
    };
    let new = bcd::update(&a, &old, &edit, &b)?;
    assert_eq!(new, bcd::read(&b)?);
    assert_eq!(new.timeout, Some(9));
    assert_eq!(new.default.as_deref(), Some(B));
    assert_eq!(new.order, [B, A]);
    assert_eq!(new.item(A).unwrap().title, "系统");
    assert_eq!(fs::read(&a)?, orig);
    assert!(bcd::update(&a, &old, &edit, &a).is_err());
    assert!(bcd::update(&b, &old, &edit, &never).is_err());
    for bad in [
        Changes {
            timeout: Some(256),
            ..Default::default()
        },
        Changes {
            order: Some(vec![A.into(), A.into()]),
            ..Default::default()
        },
        Changes {
            default: Some(M.into()),
            ..Default::default()
        },
        Changes {
            rename: Some((A.into(), "too long".repeat(20))),
            ..Default::default()
        },
        Changes {
            rename: Some((A.into(), "工具盘".into())),
            ..Default::default()
        },
        Changes::default(),
    ] {
        assert!(bcd::update(&a, &old, &bad, &never).is_err());
        assert!(!never.exists())
    }
    for len in [0, 10, 4096, orig.len() - 1] {
        fs::write(&a, &orig[..len])?;
        assert!(bcd::read(&a).is_err())
    }
    // Changing the first title's UTF-16 letter is valid data; the digest must
    // still catch this as a stale source before publishing any edits.
    let mut changed = orig.clone();
    changed[4132] = b'E';
    fs::write(&a, &changed)?;
    assert_eq!(bcd::read(&a)?.item(A).unwrap().title, "Eindows First");
    assert!(bcd::update(&a, &old, &edit, &never).is_err());
    assert!(!never.exists());
    // 4164 is the next cell's vk signature, not the text payload.
    for index in [8, 508, 4096, 4100, 4104, 4128, 4164] {
        let mut bytes = orig.clone();
        bytes[index] ^= 0xab;
        fs::write(&a, bytes)?;
        assert!(
            bcd::read(&a).is_err(),
            "did not reject structural error at {index}"
        );
    }
    Ok(())
}
#[test]
#[ignore = "set STRATA_EFI_SAMPLE and STRATA_BIOS_SAMPLE to copies of Windows DVD BCD templates"]
fn actual_installation_media() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    for (key, ext) in [
        ("STRATA_EFI_SAMPLE", ".efi"),
        ("STRATA_BIOS_SAMPLE", ".exe"),
    ] {
        let p = PathBuf::from(std::env::var(key)?);
        let prior = fs::read(&p)?;
        let m = bcd::read(&p)?;
        assert_eq!(m.timeout, Some(30));
        let id = m.default.as_deref().unwrap();
        let x = m.item(id).unwrap();
        assert_eq!(x.title, "Windows Setup");
        assert!(x.loader.ends_with(ext) && x.winpe);
        assert!(
            x.image_hint
                .as_ref()
                .is_some_and(|s| s.to_ascii_lowercase().ends_with("boot.wim"))
        );
        let changes = Changes {
            timeout: Some(12),
            rename: Some((id.into(), "系统安装".into())),
            ..Default::default()
        };
        let dest = tmp.path().join(key);
        let edited = bcd::update(&p, &m, &changes, &dest)?;
        assert_eq!(edited.timeout, Some(12));
        assert_eq!(edited.item(id).unwrap().title, "系统安装");
        assert_eq!(edited, bcd::read(&dest)?);
        assert_eq!(prior, fs::read(&p)?);
    }
    Ok(())
}
