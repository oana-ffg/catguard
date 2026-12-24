//! Renders every window and tray icon to PNG files, for checking the layout.
//!
//!     cargo run -p catguard-app --example ui_snapshot -- <output directory>
//!
//! The windows stay outside the visible desktop and never take the focus. Nothing
//! is guarded, stored, or sent: the app behind them has no hooks and keeps its
//! settings in a temporary directory.

#[path = "../tests/support/mod.rs"]
mod support;

use catguard_app::platform::poster::Poster;
use catguard_app::platform::system;
use catguard_app::ui::about::AboutWindow;
use catguard_app::ui::form::Form;
use catguard_app::ui::icons;
use catguard_app::ui::report::ReportWindow;
use catguard_app::ui::settings::{Page, SettingsWindow};
use catguard_core::coordinator::{Command, NewTarget, SecretState};
use catguard_core::http_client::{HttpRequest, HttpResponse, HttpTransport, TransportError};
use catguard_core::issue::client::IssueIntakeClient;
use catguard_core::issue::model::IssueReportModel;
use catguard_core::issue::report::IssueReportContext;
use catguard_core::protection::ProtectionKind;
use image::RgbaImage;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use support::{SECRET, TestApp};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleBitmap, CreateCompatibleDC,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, HGDIOBJ, ReleaseDC, SelectObject,
    UpdateWindow,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetWindowRect, MSG, PM_REMOVE, PW_RENDERFULLCONTENT, PeekMessageW,
    SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, ShowWindow,
    WS_EX_TOOLWINDOW,
};

struct Offline;

impl HttpTransport for Offline {
    fn send(&self, _: &HttpRequest) -> Result<HttpResponse, TransportError> {
        Err(TransportError("offline".to_owned()))
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let output = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or("name an output directory")?,
    );
    std::fs::create_dir_all(&output)?;
    icon_sheet(&output)?;

    let main = Poster::new(HWND::default());
    capture(AboutWindow::create(main)?.form(), &output, "about")?;

    let (app, peer) = (TestApp::start(), TestApp::start());
    let settings = SettingsWindow::create(main, app.events().clone(), app.runtime.snapshot())?;
    capture(settings.form(), &output, "settings-general")?;
    settings.show_page(Page::Webhooks);
    capture(settings.form(), &output, "settings-webhooks-empty")?;

    // Everything at its fullest.
    for (name, base_url) in [
        ("Brunnr", peer.address()),
        ("Office laptop", "http://192.168.50.10:38471".to_owned()),
    ] {
        let target = NewTarget {
            name: name.to_owned(),
            base_url,
            source_id: "manual-loki".to_owned(),
            secret: SECRET.replace("loopback", "wrong"),
        };
        app.events().ask(|reply| Command::AddTarget(target, reply));
    }
    app.events().command(Command::ArmManually);
    app.events()
        .command(Command::SetIncomingWebhookPort("80".to_owned()));
    app.wait_for("the refusal", |snapshot| {
        snapshot.webhooks.targets.iter().any(|t| t.issue.is_some())
            && snapshot.webhooks.form_issue.is_some()
    });
    let mut snapshot = (*app.runtime.snapshot()).clone();
    let long = "The saved rescue phrase could not be read. Open Settings and retry, or save a \
                new phrase. Windows Credential Manager: Access is denied. (0x80070005)";
    snapshot.protection = catguard_core::protection::ProtectionState::Unavailable(long.to_owned());
    snapshot.rescue_phrase_issue = Some(long.to_owned());
    snapshot.active_remote_sources = vec!["focus-brunnr".into(), "desk-camera".into()];
    snapshot.settings_message =
        Some("Manual arm latched until a circle or the rescue phrase bypasses it.".to_owned());
    snapshot.webhooks.listener_issue = Some(
        "Webhooks could not listen on port 38471: Only one usage of each socket address \
         (protocol/network address/port) is normally permitted. (os error 10048)"
            .to_owned(),
    );
    snapshot.webhooks.secret = SecretState::Unreadable(
        "The incoming webhook secret could not be read. Retry in Settings.".to_owned(),
    );
    settings.refresh(Arc::new(snapshot));
    capture(settings.form(), &output, "settings-webhooks-full")?;
    settings.show_page(Page::General);
    capture(settings.form(), &output, "settings-general-full")?;

    let mut model = IssueReportModel::new(IssueReportContext {
        app_version: "0.3.1".to_owned(),
        os: system::windows_description(),
    });
    model.draft.summary = "The circle is not recognized".to_owned();
    model.draft.message = "First line\nSecond line with an emoji 🐈".to_owned();
    let model = Arc::new(Mutex::new(model));
    let client = IssueIntakeClient::new(Arc::new(Offline));
    let open = || {
        let (events, client) = (app.events().clone(), client.clone());
        ReportWindow::create(main, 0, events, client, Arc::clone(&model))
    };
    capture(open()?.form(), &output, "report")?;
    let submission = {
        let mut model = model.lock().unwrap();
        model.draft.diagnostics = app
            .events()
            .ask(|reply| Command::Diagnostics(model.context().clone(), reply));
        model.begin_submission(SystemTime::now()).unwrap()
    };
    capture(open()?.form(), &output, "report-sending")?;
    let result = client.submit(&submission.report, &submission.cancelled, &mut |_| Ok(()));
    model.lock().unwrap().finish(&submission, result);
    capture(open()?.form(), &output, "report-failed")?;
    let submission = model
        .lock()
        .unwrap()
        .begin_submission(SystemTime::now())
        .unwrap();
    model.lock().unwrap().finish(&submission, Ok(()));
    capture(open()?.form(), &output, "report-sent")?;
    Ok(())
}

fn capture(form: &Form, output: &Path, name: &str) -> Result<(), Box<dyn Error>> {
    let window = form.window();
    // SAFETY: works on this thread's own window and on objects created here.
    unsafe {
        let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
        // A tool window gets no taskbar button.
        use windows::Win32::UI::WindowsAndMessaging::{GWL_EXSTYLE, SetWindowLongPtrW};
        SetWindowLongPtrW(window, GWL_EXSTYLE, WS_EX_TOOLWINDOW.0 as isize);
        SetWindowPos(window, None, -20_000, -20_000, 0, 0, flags)?;
        let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
        let _ = UpdateWindow(window);
        // The desktop compositor needs a few frames before there is something to copy.
        let mut message = MSG::default();
        for _ in 0..10 {
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&message);
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        let mut area = RECT::default();
        GetWindowRect(window, &mut area)?;
        let (width, height) = (area.right - area.left, area.bottom - area.top);
        let screen = GetDC(None);
        let context = CreateCompatibleDC(Some(screen));
        let bitmap = CreateCompatibleBitmap(screen, width, height);
        let previous = SelectObject(context, HGDIOBJ::from(bitmap));
        PrintWindow(window, context, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).ok()?;
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = vec![0_u8; (width * height * 4) as usize];
        SelectObject(context, previous);
        GetDIBits(
            context,
            bitmap,
            0,
            height as u32,
            Some(pixels.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        );
        let _ = DeleteObject(HGDIOBJ::from(bitmap));
        let _ = DeleteDC(context);
        ReleaseDC(None, screen);
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
            pixel[3] = 255;
        }
        RgbaImage::from_raw(width as u32, height as u32, pixels)
            .ok_or("the capture has the wrong size")?
            .save(output.join(format!("{name}.png")))?;
        let _ = ShowWindow(window, windows::Win32::UI::WindowsAndMessaging::SW_HIDE);
    }
    Ok(())
}

/// All icons at common sizes on a light and a dark taskbar.
fn icon_sheet(output: &Path) -> Result<(), Box<dyn Error>> {
    const SIZES: [u32; 4] = [16, 20, 24, 32];
    const ZOOM: u32 = 4;
    const CELL: u32 = 36;
    let states = [
        ProtectionKind::InputActive,
        ProtectionKind::Guarded,
        ProtectionKind::Bypassed,
        ProtectionKind::Unavailable,
    ];
    let mut sheet = RgbaImage::new(CELL * ZOOM * 8, CELL * ZOOM * 4);
    for (row, state) in (0..).zip(states) {
        for (column, size) in (0..).zip([SIZES, SIZES].concat()) {
            let icon = icons::render(state, size);
            let background = if column < 4 { 0xF3 } else { 0x20 };
            for y in 0..CELL * ZOOM {
                for x in 0..CELL * ZOOM {
                    let mut color = [background; 3];
                    let (icon_x, icon_y) = (x / ZOOM, y / ZOOM);
                    if icon_x < size && icon_y < size {
                        let at = ((icon_y * size + icon_x) * 4) as usize;
                        let transparency = 255 - u32::from(icon[at + 3]);
                        // The icon is premultiplied and stores blue first.
                        color = [2, 1, 0].map(|channel| {
                            let behind = u32::from(background) * transparency / 255;
                            (u32::from(icon[at + channel]) + behind) as u8
                        });
                    }
                    let [red, green, blue] = color;
                    sheet.put_pixel(
                        column * CELL * ZOOM + x,
                        row * CELL * ZOOM + y,
                        image::Rgba([red, green, blue, 255]),
                    );
                }
            }
        }
    }
    sheet.save(output.join("icons.png"))?;
    Ok(())
}
