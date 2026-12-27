use std::fmt::Write;
use strata::preview::{Display, preview};
fn doc() -> Vec<u8> {
    let mut result = String::from("%PDF-1.4\n");
    let mut offsets = vec![];
    let mut push = |obj: &str| {
        offsets.push(result.len());
        writeln!(&mut result, "{} 0 obj\n{obj}\nendobj", offsets.len()).unwrap();
    };
    push("<< /Type /Catalog /Pages 2 0 R >>");
    push("<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>");
    for i in [5, 6] {
        push(&format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 320 180] /Resources << >> /Contents {i} 0 R >>"
        ));
    }
    for color in ["1 0 0", "0 0 1"] {
        let text = format!("{color} rg 0 0 320 180 re f");
        push(&format!(
            "<< /Length {} >>\nstream\n{text}\nendstream",
            text.len()
        ));
    }
    let xref = result.len();
    result += "xref\n0 7\n0000000000 65535 f \n";
    for offset in offsets {
        writeln!(&mut result, "{offset:010} 00000 n ").unwrap()
    }
    writeln!(
        &mut result,
        "trailer\n<< /Root 1 0 R /Size 7 >>\nstartxref\n{xref}\n%%EOF"
    )
    .unwrap();
    result.into_bytes()
}
fn check_color(display: &Display, channel: usize, marker: bool) {
    let Display::Image {
        width,
        height,
        rgba,
        caption,
    } = display
    else {
        panic!("expected a frame")
    };
    let at = (height / 2 * width + width / 2) * 4;
    let pix = &rgba[at..at + 3];
    assert!(
        pix[channel] > 190 && pix[(channel + 1) % 3] < 48 && pix[(channel + 2) % 3] < 48,
        "{caption} {pix:?}"
    );
    if marker {
        let top = 4 * (width * 3 + width / 2);
        let pix = &rgba[top..top + 3];
        assert!(
            pix.iter().all(|&x| x > 205),
            "upside-down frame {caption} {pix:?}"
        );
    }
}
fn pdf_select_page_and_check_pixels() {
    let bytes = doc();
    let n = bytes.len() as u64;
    let p = preview("pages.pdf".into(), String::new(), bytes, n);
    check_color(&p.display, 0, false);
    let doc = p.pages.unwrap();
    assert_eq!(doc.count, 2);
    check_color(&doc.render(1).unwrap(), 2, false);
    assert!(doc.render(2).is_err());
}
fn decode_silence_without_output() {
    let mut header = b"RIFF".to_vec();
    header.extend(8036u32.to_le_bytes());
    header.extend(b"WAVEfmt ");
    header.extend(16u32.to_le_bytes());
    header.extend([1, 0, 1, 0]);
    header.extend(16000u32.to_le_bytes());
    header.extend(32000u32.to_le_bytes());
    header.extend([2, 0, 16, 0]);
    header.extend(b"data");
    header.extend(8000u32.to_le_bytes());
    header.resize(8044, 0);
    let p = preview("silence.wav".into(), String::new(), header, 8044);
    assert!(
        p.clip
            .as_ref()
            .is_some_and(|c| !c.video && c.duration == 2_500_000)
    );
    assert!(matches!(&p.display,Display::Image{caption,..}if caption.contains("16000 Hz")));
}
fn silent_video_and_seek() -> anyhow::Result<()> {
    let root = std::path::PathBuf::from(std::env::var_os("STRATA_TEST_MEDIA").unwrap());
    let data = std::fs::read(root.join("frames.mp4"))?;
    let (v, duration, video) = strata::av::decode(&data, "video/mp4")?;
    assert!(video && duration >= 19_000_000);
    check_color(&v, 0, true);
    let clip = strata::av::Clip {
        data: std::sync::Arc::new(data),
        mime: "video/mp4",
        duration,
        video,
    };
    check_color(&clip.render(0.8)?, 2, true);
    Ok(())
}
#[test]
fn preview_on_separate_workers() -> anyhow::Result<()> {
    let _runtime = strata::av::Runtime::start()?;
    let video = std::env::var_os("STRATA_TEST_MEDIA").is_some();
    for _ in 0..if video { 5 } else { 2 } {
        std::thread::spawn(decode_silence_without_output)
            .join()
            .unwrap();
        std::thread::spawn(pdf_select_page_and_check_pixels)
            .join()
            .unwrap();
        if video {
            std::thread::spawn(silent_video_and_seek).join().unwrap()?;
        }
    }
    if video {
        println!("5 cycles of PCM, PDF and MPEG-4 on 15 workers: all pixel checks passed");
    }
    Ok(())
}

#[test]
#[ignore = "needs the generated silent MPEG-4 fixture from tests/media-fixture.py"]
fn continuous_frames_and_fallback() -> anyhow::Result<()> {
    use std::time::{Duration, Instant};
    use strata::av::{Clip, Movie, MovieEvent};
    let _runtime = strata::av::Runtime::start()?;
    let path = std::path::PathBuf::from(std::env::var_os("STRATA_TEST_MEDIA").unwrap());
    let data = std::fs::read(path.join("frames.mp4"))?;
    let clip = Clip {
        data: std::sync::Arc::new(data),
        mime: "video/mp4",
        duration: 20_000_000,
        video: true,
    };
    check_color(&clip.render(0.40)?, 0, true);
    check_color(&clip.render(0.50)?, 2, true);
    check_color(&clip.render(0.995)?, 2, true);
    assert!(clip.render(f64::NAN).is_err());
    for (gpu, fraction, start_index) in [
        (false, 0., 0u64),
        (true, 0., 0),
        (false, 0.6, 12),
        (true, 0.6, 12),
        (false, 0.995, 19),
    ] {
        let start = Instant::now();
        let mut movie = Movie::open(&clip, fraction, gpu)?;
        let mut count = 0;
        let mut hw = 0;
        let mut surfaces = 0;
        let mut previous = None;
        loop {
            assert!(start.elapsed() < Duration::from_secs(40));
            match movie.tick()? {
                MovieEvent::Waiting => std::thread::sleep(Duration::from_millis(6)),
                MovieEvent::End => break,
                MovieEvent::Picture {
                    pts,
                    frame,
                    device,
                    surface,
                } => {
                    if let Some(t) = previous {
                        assert!(pts > t)
                    }
                    previous = Some(pts);
                    assert!(
                        pts.abs_diff((start_index + count as u64) * 1_000_000) < 1000,
                        "unexpected pts {pts}"
                    );
                    assert!(gpu || !device);
                    assert!(!surface || device);
                    check_color(&frame, if pts < 10_000_000 { 0 } else { 2 }, true);
                    count += 1;
                    hw += usize::from(device);
                    surfaces += usize::from(surface);
                }
            }
        }
        println!("movie gpu={gpu} fraction={fraction} count={count} d3d11={hw} dxgi={surfaces}");
        assert_eq!(count as u64, 20 - start_index);
        if fraction == 0. {
            assert!(start.elapsed() >= Duration::from_millis(1800))
        }
        assert!(previous.is_some_and(|n| n >= 18_900_000));
    }
    Ok(())
}
