//! The sleep screens and deep sleep.
extern crate alloc;

use crate::{
    app::{Device, ensure_epd},
    buttons, capture, home, library,
    reader::reader_style,
    serial::Out,
    tokens,
};
use alloc::string::String;
use core::fmt::Write;
use x3_core::reader::{FRAME_LEN, Frame};

/// Panel to deep sleep (the image stays), then the chip to deep sleep. Wakes
/// on the power button (GPIO3 low). Waking restarts the chip; the hello line
/// then shows the wake cause. `screen` draws the sleep screen first (false
/// when a timer wake goes straight back to sleep with it still showing).
pub fn deep_sleep(dev: &mut Device<'_>, out: &mut Out<'_>, screen: bool) {
    use esp_hal::rtc_cntl::sleep::{RtcioWakeupSource, TimerWakeupSource, WakeupLevel};
    // A Power press that sent us here must be released first, or the held
    // button wakes the chip again at once.
    while buttons::sample().power_pressed {
        esp_hal::delay::Delay::new().delay_millis(20);
    }
    if screen {
        sleep_screen(dev, out);
    }
    if dev.epd_ready {
        let r = dev.epd.sleep();
        let _ = writeln!(out, "sleep: panel {r:?}");
    }
    // On USB the ESP32-C3 hangs entering deep sleep (2026-11-02: no
    // wake until unplugged; deep sleep on battery works). Stand by instead:
    // poll Power every 100 ms and restart on a press, as a wake would. If
    // USB goes away meanwhile, fall through to deep sleep.
    if dev.power.host() {
        let _ = writeln!(out, "sleep: on USB, standing by; press Power to wake");
        out.flush();
        loop {
            esp_hal::delay::Delay::new().delay_millis(100);
            if buttons::sample().power_pressed {
                esp_hal::system::software_reset();
            }
            if !dev.power.host() {
                break;
            }
        }
    }
    let _ = writeln!(out, "sleep: deep sleep now; wake with the power button");
    out.flush();
    esp_hal::delay::Delay::new().delay_millis(300);
    // SAFETY: GPIO3 belongs to the button reader, which never runs again:
    // deep sleep does not return, and waking restarts the chip.
    let mut power = unsafe { esp_hal::peripherals::GPIO3::steal() };
    let mut pins: [(&mut dyn esp_hal::gpio::RtcPinWithResistors, WakeupLevel); 1] =
        [(&mut power, WakeupLevel::Low)];
    let button = RtcioWakeupSource::new(&mut pins);
    // The button alone did not wake the chip (2026-11-02); with a
    // timer beside it, as in the 2026-10-27 test, it does. The timer is
    // long, and a timer wake goes straight back to sleep (see `app::main`).
    let timer = TimerWakeupSource::new(core::time::Duration::from_secs(6 * 3600));
    dev.power.rtc.sleep_deep(&[&timer, &button]);
}

/// The picture the X3 keeps while asleep: mostly white, no black blocks, so
/// nothing is held that could ghost. One clean cycle first, then a full
/// refresh, so the image is settled before the panel powers down.
fn sleep_screen(dev: &mut Device<'_>, out: &mut Out<'_>) {
    if dev.keep_picture && dev.epd_ready {
        let _ = writeln!(out, "sleep: the open picture stays");
        return;
    }
    if sleep_picture(dev, out) {
        return;
    }
    let mut body = String::from("Press Power to wake.");
    if let Some(h) = &library::summary(dev).hero {
        let _ = write!(body, "\n\nReading: {}\n{}% read", h.title(), h.percent);
    }
    sleep_text(dev, out, &body);
}

/// The picture chosen in Pictures (Confirm on a picture), if there is one
/// and it is still on the card.
fn sleep_picture(dev: &mut Device<'_>, out: &mut Out<'_>) -> bool {
    let mut buf = [0u8; 50];
    let Some(item) = tokens::sleep_picture(dev, &mut buf) else {
        return false;
    };
    if !ensure_epd(dev, out) {
        return false;
    }
    let _ = dev.epd.clean(1);
    let r = tokens::draw(dev, out, item, false);
    let _ = writeln!(out, "sleep: picture {item}: {r:?}");
    r.is_ok()
}

/// The text sleep screen: "Sleeping", the article being read, Press Power.
#[inline(never)] // owns a frame
fn sleep_text(dev: &mut Device<'_>, out: &mut Out<'_>, body: &str) {
    let Some(style) = reader_style() else {
        return;
    };
    if !ensure_epd(dev, out) {
        return;
    }
    let bar = home::Bar::read(dev);
    let _ = dev.epd.clean(1);
    let mut buf = [0u8; FRAME_LEN];
    let mut frame = Frame(&mut buf);
    x3_core::gui::message(
        &mut frame,
        &style,
        &bar.status(),
        "Sleeping",
        body,
        x3_core::gui::Keys::NONE,
    );
    capture::send(out, "bw", &frame);
    let r = dev.epd.full(&frame);
    let _ = writeln!(out, "sleep: screen {r:?}");
}
