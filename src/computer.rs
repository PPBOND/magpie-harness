use anyhow::Result;
use serde_json::Value;

#[cfg(windows)]
mod windows {
    use super::*;
    use anyhow::{Context, ensure};
    use image::{ExtendedColorType, codecs::jpeg::JpegEncoder};
    use serde_json::json;
    use std::{mem::size_of, ptr::null_mut};
    use windows_sys::Win32::{
        Graphics::Gdi::*,
        UI::{HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    };

    struct Dpi(DPI_AWARENESS_CONTEXT);

    impl Drop for Dpi {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { SetThreadDpiAwarenessContext(self.0) };
            }
        }
    }

    #[derive(Default)]
    struct Screen {
        screen: HDC,
        canvas: HDC,
        bitmap: HBITMAP,
        previous: HGDIOBJ,
    }

    impl Drop for Screen {
        fn drop(&mut self) {
            unsafe {
                if !self.previous.is_null() {
                    SelectObject(self.canvas, self.previous);
                }
                if !self.bitmap.is_null() {
                    DeleteObject(self.bitmap);
                }
                if !self.canvas.is_null() {
                    DeleteDC(self.canvas);
                }
                if !self.screen.is_null() {
                    ReleaseDC(null_mut(), self.screen);
                }
            }
        }
    }

    pub fn run(input: &Value) -> Result<Value> {
        let action = input["action"]
            .as_str()
            .context("Missing computer action")?;
        match action {
            "screenshot" | "click" | "move" | "scroll" => {
                let dpi = Dpi(unsafe {
                    SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
                });
                ensure!(
                    !dpi.0.is_null(),
                    "Cannot establish physical screen coordinates"
                );
                let (width, height) =
                    unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
                if action == "screenshot" {
                    return capture(width, height);
                }
                inject(&pointer(input, action, width, height)?)?;
                Ok(Value::from(format!("{action} completed.")))
            }
            "type" => {
                let text = input["text"].as_str().context("Missing text")?;
                let units: Vec<_> = text.encode_utf16().take(2049).collect();
                ensure!(
                    (1..=2048).contains(&units.len()),
                    "Type requires 1 to 2048 UTF-16 units"
                );
                let events: Vec<_> = units
                    .into_iter()
                    .flat_map(|unit| {
                        [
                            key(0, unit, KEYEVENTF_UNICODE),
                            key(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP),
                        ]
                    })
                    .collect();
                inject(&events)?;
                Ok(Value::from("Typed text."))
            }
            "press" => {
                let keys = input["key"].as_str().context("Missing key")?;
                inject(&shortcut(keys)?)?;
                Ok(Value::from("Pressed keys."))
            }
            _ => anyhow::bail!("Unknown computer action"),
        }
    }

    fn capture(width: i32, height: i32) -> Result<Value> {
        ensure!(
            width > 0 && height > 0 && i64::from(width) * i64::from(height) <= 20_000_000,
            "Primary display size is unsupported"
        );
        let mut screen = Screen::default();
        let mut pixels = null_mut();
        let mut info = BITMAPINFO::default();
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        };
        // The DIB stays selected and owned by Screen until encoding finishes.
        unsafe {
            screen.screen = GetDC(null_mut());
            ensure!(!screen.screen.is_null(), "Primary display is unavailable");
            screen.canvas = CreateCompatibleDC(screen.screen);
            ensure!(!screen.canvas.is_null(), "Create capture surface failed");
            screen.bitmap = CreateDIBSection(
                screen.screen,
                &info,
                DIB_RGB_COLORS,
                &mut pixels,
                null_mut(),
                0,
            );
            ensure!(
                !screen.bitmap.is_null() && !pixels.is_null(),
                "Allocate capture bitmap failed"
            );
            screen.previous = SelectObject(screen.canvas, screen.bitmap);
            ensure!(!screen.previous.is_null(), "Select capture bitmap failed");
            ensure!(
                BitBlt(
                    screen.canvas,
                    0,
                    0,
                    width,
                    height,
                    screen.screen,
                    0,
                    0,
                    SRCCOPY | CAPTUREBLT
                ) != 0,
                "Capture primary display failed"
            );
            ensure!(GdiFlush() != 0, "Flush screen capture failed");
            let bgra = std::slice::from_raw_parts(
                pixels.cast::<u8>(),
                width as usize * height as usize * 4,
            );
            let image = encode(width as u32, height as u32, bgra)?;
            Ok(
                json!([{"type":"text","text":format!("Primary display: {width} × {height} pixels, origin (0, 0).")}, image]),
            )
        }
    }

    fn encode(width: u32, height: u32, bgra: &[u8]) -> Result<Value> {
        let mut rgb = Vec::with_capacity(bgra.len() / 4 * 3);
        for pixel in bgra.chunks_exact(4) {
            rgb.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
        }
        let mut jpg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpg, 80).encode(
            &rgb,
            width,
            height,
            ExtendedColorType::Rgb8,
        )?;
        crate::images::encoded("image/jpeg", &jpg)
    }

    fn send(events: &[INPUT]) -> usize {
        unsafe {
            SendInput(
                events.len() as u32,
                events.as_ptr(),
                size_of::<INPUT>() as i32,
            ) as usize
        }
    }

    fn inject(events: &[INPUT]) -> Result<()> {
        let sent = send(events);
        if sent == events.len() {
            return Ok(());
        }
        let release = pending_releases(events, sent);
        if !release.is_empty() && send(release) != release.len() {
            anyhow::bail!("Partial input. Windows could not release all pressed keys or buttons");
        }
        anyhow::bail!(
            "Windows accepted {sent} of {} input events. Check the desktop before retrying",
            events.len()
        )
    }

    fn pending_releases(events: &[INPUT], sent: usize) -> &[INPUT] {
        if sent == 0 || sent >= events.len() {
            return &[];
        }
        // Shortcuts release in reverse order. Text and mouse clicks use adjacent pairs.
        if events[0].r#type == INPUT_KEYBOARD {
            if unsafe { events[0].Anonymous.ki.dwFlags } & KEYEVENTF_UNICODE == 0 {
                return &events[sent.max(events.len() - sent)..];
            }
            if sent % 2 == 1 {
                return &events[sent..sent + 1];
            }
        } else if events.len() == 3 && sent == 2 {
            return &events[2..];
        }
        &[]
    }

    fn pointer(input: &Value, action: &str, width: i32, height: i32) -> Result<Vec<INPUT>> {
        let mut events = Vec::with_capacity(3);
        if action != "scroll" || input.get("x").is_some() || input.get("y").is_some() {
            let coordinate = |axis: &str, limit: i32| -> Result<i32> {
                let pixel = input[axis]
                    .as_i64()
                    .filter(|value| (0..i64::from(limit)).contains(value))
                    .with_context(|| format!("{axis} is outside the primary display"))?;
                Ok(((2 * pixel + 1) * 32768 / i64::from(limit)) as i32)
            };
            // Send the move and click together so other input cannot land between them.
            let mut motion = mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE, 0);
            motion.Anonymous.mi.dx = coordinate("x", width)?;
            motion.Anonymous.mi.dy = coordinate("y", height)?;
            events.push(motion);
        }
        if action == "click" {
            let (down, up) = match input.get("button").map(Value::as_str) {
                None | Some(Some("left")) => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
                Some(Some("right")) => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
                Some(Some("middle")) => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
                _ => anyhow::bail!("Unknown mouse button"),
            };
            events.extend([mouse(down, 0), mouse(up, 0)]);
        } else if action == "scroll" {
            let ticks = input["ticks"]
                .as_i64()
                .filter(|value| (-20..=20).contains(value) && *value != 0)
                .context("Scroll ticks must be nonzero and between -20 and 20")?;
            events.push(mouse(MOUSEEVENTF_WHEEL, (ticks as i32 * 120) as u32));
        }
        Ok(events)
    }

    fn mouse(flags: u32, data: u32) -> INPUT {
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dwFlags: flags,
                    mouseData: data,
                    ..Default::default()
                },
            },
        }
    }

    fn key(vk: u16, scan: u16, flags: u32) -> INPUT {
        let extended = matches!(
            vk,
            VK_LWIN
                | VK_DELETE
                | VK_HOME
                | VK_END
                | VK_LEFT
                | VK_RIGHT
                | VK_UP
                | VK_DOWN
                | VK_PRIOR
                | VK_NEXT
        );
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: scan,
                    dwFlags: if extended {
                        flags | KEYEVENTF_EXTENDEDKEY
                    } else {
                        flags
                    },
                    ..Default::default()
                },
            },
        }
    }

    fn shortcut(text: &str) -> Result<Vec<INPUT>> {
        ensure!(text.len() <= 64, "Key combination is too long");
        let text = text.to_ascii_uppercase();
        let codes: Vec<_> = text
            .split('+')
            .map(|name| {
                let code = match name.trim() {
                    "CTRL" => VK_CONTROL,
                    "ALT" => VK_MENU,
                    "SHIFT" => VK_SHIFT,
                    "WIN" => VK_LWIN,
                    "ENTER" => VK_RETURN,
                    "ESC" => VK_ESCAPE,
                    "TAB" => VK_TAB,
                    "SPACE" => VK_SPACE,
                    "BACKSPACE" => VK_BACK,
                    "DELETE" => VK_DELETE,
                    "HOME" => VK_HOME,
                    "END" => VK_END,
                    "LEFT" => VK_LEFT,
                    "RIGHT" => VK_RIGHT,
                    "UP" => VK_UP,
                    "DOWN" => VK_DOWN,
                    "PAGEUP" => VK_PRIOR,
                    "PAGEDOWN" => VK_NEXT,
                    name if name.len() == 1 && name.as_bytes()[0].is_ascii_alphanumeric() => {
                        u16::from(name.as_bytes()[0])
                    }
                    name if name.starts_with('F') => {
                        let function = name[1..]
                            .parse::<u16>()
                            .ok()
                            .filter(|n| (1..=12).contains(n))
                            .context("Unsupported function key")?;
                        VK_F1 + function - 1
                    }
                    _ => anyhow::bail!("Unsupported key name"),
                };
                Ok(code)
            })
            .collect::<Result<_>>()?;
        ensure!(
            (1..=5).contains(&codes.len()),
            "Expected between one and five keys"
        );
        Ok(codes
            .iter()
            .map(|&code| key(code, 0, 0))
            .chain(
                codes
                    .iter()
                    .rev()
                    .map(|&code| key(code, 0, KEYEVENTF_KEYUP)),
            )
            .collect())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn pointer_sequences_validate_all_coordinates_before_input() {
            let click = pointer(
                &json!({"x":1919,"y":0,"button":"right"}),
                "click",
                1920,
                1080,
            )
            .unwrap();
            assert_eq!(click.len(), 3);
            assert!(pending_releases(&click, 1).is_empty());
            let scroll =
                pointer(&json!({"x":0,"y":1079,"ticks":-2}), "scroll", 1920, 1080).unwrap();
            assert_eq!(scroll.len(), 2);
            assert!(pending_releases(&scroll, 1).is_empty());
            unsafe {
                assert_eq!(click[0].Anonymous.mi.dx * 1920 / 65536, 1919);
                assert_eq!(click[0].Anonymous.mi.dy * 1080 / 65536, 0);
                assert_eq!(
                    pending_releases(&click, 2)[0].Anonymous.mi.dwFlags,
                    MOUSEEVENTF_RIGHTUP
                );
                assert_eq!(scroll[0].Anonymous.mi.dy * 1080 / 65536, 1079);
                assert_eq!(scroll[1].Anonymous.mi.mouseData as i32, -240);
            }
            assert!(pointer(&json!({"x":1920,"y":0}), "click", 1920, 1080).is_err());
            assert!(pointer(&json!({"x":0,"ticks":1}), "scroll", 1920, 1080).is_err());
            assert!(pointer(&json!({"ticks":0}), "scroll", 1920, 1080).is_err());
        }

        #[test]
        fn encodes_capture_and_balances_shortcut_events() {
            let image = encode(2, 1, &[0, 0, 255, 255, 255, 0, 0, 255]).unwrap();
            assert_eq!(image["source"]["media_type"], "image/jpeg");
            let keys = shortcut("Ctrl+Shift+F3").unwrap();
            assert_eq!(keys.len(), 6);
            for sent in 0..=6 {
                assert_eq!(pending_releases(&keys, sent).len(), sent.min(6 - sent));
            }
            let arrow = shortcut("Left").unwrap();
            unsafe {
                assert_eq!(
                    arrow[1].Anonymous.ki.dwFlags,
                    KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP
                );
                assert_eq!(keys[0].Anonymous.ki.wVk, VK_CONTROL);
                assert_eq!(keys[5].Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
            }
            assert!(shortcut("Control+A").is_err());
        }
    }
}

pub async fn run(input: &Value) -> Result<Value> {
    #[cfg(windows)]
    {
        if input["action"] != "screenshot" {
            return windows::run(input);
        }
        let input = input.clone();
        tokio::task::spawn_blocking(move || windows::run(&input)).await?
    }
    #[cfg(not(windows))]
    {
        let _ = input;
        anyhow::bail!("Computer Use requires Windows")
    }
}
