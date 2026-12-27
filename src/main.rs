#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod ui;
use eframe::egui;
/// Eframe sizes are logical pixels. Reserve title bar and borders above
/// the working area so the close control and bottom actions remain visible.
fn fit_window(small: bool, desktop: [f32; 2]) -> ([f32; 2], [f32; 2], f32) {
    let preferred = if small {
        [940.0f32, 680.0]
    } else {
        [1280.0, 836.0]
    };
    let inner = [
        preferred[0].min((desktop[0] - 24.).max(480.)),
        preferred[1].min((desktop[1] - 54.).max(340.)),
    ];
    let zoom = (inner[0] / 900.).min(inner[1] / 600.).clamp(0.65, 1.);
    (inner, [inner[0].min(900.), inner[1].min(600.)], zoom)
}
fn work_area() -> [f32; 2] {
    use windows_sys::Win32::{
        Foundation::RECT,
        UI::{
            HiDpi::GetDpiForSystem,
            WindowsAndMessaging::{SPI_GETWORKAREA, SystemParametersInfoW},
        },
    };
    let mut rect = RECT::default();
    // SAFETY: SPI_GETWORKAREA writes exactly one RECT into this valid buffer.
    let ok = unsafe {
        SystemParametersInfoW(SPI_GETWORKAREA, 0, std::ptr::addr_of_mut!(rect).cast(), 0)
    };
    if ok == 0 || rect.right <= rect.left || rect.bottom <= rect.top {
        return [1366., 900.];
    }
    // SAFETY: no arguments or pointers. The binary declares per-monitor awareness.
    let scale = unsafe { GetDpiForSystem() }.max(96) as f32 / 96.;
    [
        (rect.right - rect.left) as f32 / scale,
        (rect.bottom - rect.top) as f32 / scale,
    ]
}
fn main() -> eframe::Result<()> {
    // Keep Media Foundation and WinRT support alive across all preview workers.
    let _media_runtime = strata::av::Runtime::start().ok();
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let min = args.iter().any(|s| s == "--small");
    let icon = egui::IconData {
        rgba: include_bytes!(concat!(env!("OUT_DIR"), "/mark.rgba")).to_vec(),
        width: 128,
        height: 128,
    };
    let desktop = if args.iter().any(|s| s == "--snapshot") && args.iter().any(|s| s == "--tight") {
        [854., 510.]
    } else {
        work_area()
    };
    let (inner, minimum, zoom) = fit_window(min, desktop);
    let viewport = egui::ViewportBuilder::default()
        .with_inner_size(inner)
        .with_min_inner_size(minimum)
        .with_icon(icon)
        .with_drag_and_drop(true)
        .with_active(!args.iter().any(|s| s == "--snapshot"));
    let opts = eframe::NativeOptions {
        viewport,
        centered: true,
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    eframe::run_native(
        "盘序 Strata  ·  磁盘工作台",
        opts,
        Box::new(move |cc| {
            if zoom < 1.0 {
                cc.egui_ctx.set_zoom_factor(zoom);
            }
            Ok(Box::new(ui::App::new(cc, args)))
        }),
    )
}
#[test]
fn window_fits_logical_work_area() {
    for (w, h) in [
        (854., 510.),
        (1024., 600.),
        (1280., 680.),
        (1366., 740.),
        (1707., 1020.),
        (2560., 1380.),
    ] {
        for small in [false, true] {
            let (inner, min, z) = fit_window(small, [w, h]);
            assert!(inner[0] + 24. <= w && inner[1] + 54. <= h);
            assert!(inner[0] >= min[0] && inner[1] >= min[1]);
            assert!(inner[0] / z >= 899.9 && inner[1] / z >= 599.9);
        }
    }
}
