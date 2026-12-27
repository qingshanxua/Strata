//! Independent fixtures are documented in tests/office-fixtures.py.
//! Public legacy samples are optional. Only expected hashes are stored here.
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use strata::preview::{Display, preview};

fn load(source: &str, name: &str) -> Display {
    let dir = PathBuf::from(std::env::var_os(source).expect(source));
    let bytes = std::fs::read(dir.join(name)).unwrap();
    let len = bytes.len() as u64;
    preview(name.into(), String::new(), bytes, len).display
}

#[test]
#[ignore = "generate with tests/office-fixtures.py and set STRATA_TEST_OFFICE"]
fn modern_sheets() {
    for name in ["shared.xlsx", "inline.xlsx"] {
        let Display::Sheet(b) = load("STRATA_TEST_OFFICE", name) else {
            panic!("failed {name}")
        };
        assert_eq!(b.kind, "XLSX");
        assert_eq!(b.sheets.len(), 2);
        assert_eq!(b.sheets[0].name, "收支 & 核对");
        assert_eq!(b.sheets[1].name, "第二页");
        assert_eq!(b.sheets[0].rows[&2][&2], "第一站  A & B");
        assert_eq!(b.sheets[0].rows[&2][&4], "TRUE");
        assert_eq!(b.sheets[0].rows[&25][&27], "123.25");
        assert_eq!(b.sheets[1].rows[&1][&1], "资料");
        assert_eq!(
            b.sheets[1].rows[&3][&2],
            if name.starts_with("shared") {
                "70"
            } else {
                "〔无缓存〕"
            }
        );
        assert_eq!(b.sheets[1].rows[&9][&4], "中文复核");
        assert!(!b.limited);
    }
}
#[test]
#[ignore = "generate with tests/office-fixtures.py and set STRATA_TEST_OFFICE"]
fn binary_sheets() {
    let Display::Sheet(b) = load("STRATA_TEST_OFFICE", "biff8.xls") else {
        panic!("failed BIFF8")
    };
    assert_eq!(b.kind, "XLS");
    assert_eq!(b.sheets.len(), 2);
    let first = &b.sheets[0];
    assert_eq!(first.name, "档案");
    assert_eq!(first.rows.len(), 700);
    for i in 1..=700 {
        let row = &first.rows[&i];
        assert_eq!(row[&1], format!("第{i:04}项中文测量"));
        assert_eq!(row[&3], (i as i32 - 61).to_string());
        assert_eq!(row[&4], (f64::from(i) - 0.875).to_string());
    }
    assert_eq!(first.rows[&1][&10], "TRUE");
    assert_eq!(b.sheets[1].name, "确认");
    assert_eq!(b.sheets[1].rows[&16][&4], "已核对");
    assert!(!b.limited);
}
#[test]
#[ignore = "generate with tests/office-fixtures.py and set STRATA_TEST_OFFICE"]
fn modern_word_and_slides() {
    let Display::Text(w) = load("STRATA_TEST_OFFICE", "notes.docx") else {
        panic!()
    };
    assert!(w.contains("中文段落 & 数据一二三"));
    assert!(w.find("核对 01").unwrap() < w.find("后续文字").unwrap());
    let Display::Text(p) = load("STRATA_TEST_OFFICE", "slides.pptx") else {
        panic!()
    };
    let a = p.find("结尾页").unwrap();
    let b = p.find("银杏小径").unwrap();
    let c = p.find("第二幅 & 夕阳").unwrap();
    assert!(a < b && b < c);
}
#[test]
#[ignore = "STRATA_TEST_POI points to optional Apache POI test-data files, flat directory"]
fn binary_word_and_slides() {
    let Display::Text(w) = load("STRATA_TEST_POI", "simple.doc") else {
        panic!()
    };
    assert_eq!(
        format!("{:x}", Sha256::digest(w.as_bytes())),
        "0a3e0a6ad67e3399892b90b92be471366a0a865ce8f70bd78a9fb9f9be6057c3"
    );
    let Display::Text(w) = load("STRATA_TEST_POI", "test.doc") else {
        panic!()
    };
    assert!(w.len() > 300 && !w.contains('\u{13}') && !w.contains('\u{15}'));
    let Display::Text(p) = load("STRATA_TEST_POI", "basic_test_ppt_file.ppt") else {
        panic!()
    };
    assert!(p.starts_with("PPT "));
    assert!(
        p.split("\n\n")
            .any(|s| format!("{:x}", Sha256::digest(s.as_bytes()))
                == "2538ef00377222d5ab89f23ebdb4b6d62c2b0e96b810317b30800b14da80ae9e")
    );
}
