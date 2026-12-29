//! Start-up, the main loop, the wait for keys, and the serial commands.
use crate::{
    boot, buttons, capture, decks, epd, home, library, power, reader::reader_style, receive, rtc,
    sd, serial, sleep::deep_sleep, stack, tokens, wifi,
};
use core::fmt::Write;
use x3_core::buttons::Button;

// ESP-IDF's second-stage bootloader expects an app descriptor in the image.
esp_bootloader_esp_idf::esp_app_desc!();

const LINE_MAX: usize = 64;
const HELP: &str = "commands: help, status, receive, wifi, log, library, tokens, \
                    decks [DECK TOKEN [open|add|clear]], counts TOKENS COUNTERS, check, sleep, \
                    switch, capture on|off, time, time set YYYY-MM-DD HH:MM:SS, battery, buttons, keys, \
                    display white|black|checker|corners, sd probe, sd test MIB, i2c scan, \
                    drill TOKEN|off";

/// The hardware, and what is on the glass.
pub struct Device<'d> {
    pub layout: Result<boot::Layout, boot::Error>,
    pub flash: esp_storage::FlashStorage<'d>,
    pub epd: epd::Epd<'d>,
    pub sd_cs: esp_hal::gpio::Output<'d>,
    pub i2c: Option<esp_hal::i2c::master::I2c<'d, esp_hal::Blocking>>,
    /// RTC, light sleep and idle bookkeeping.
    pub power: power::Power<'d>,
    /// The radio. Each Wi-Fi session borrows it and switches it off after.
    pub wifi: esp_hal::peripherals::WIFI<'static>,
    pub epd_ready: bool,
    /// The glass shows a picture the author opened or just received: sleep
    /// leaves it there instead of drawing the sleep screen (ADR 032).
    pub keep_picture: bool,
}

#[esp_rtos::main]
async fn main(_spawner: embassy_executor::Spawner) -> ! {
    use esp_hal::{
        analog::adc::{Adc, AdcCalBasic, AdcConfig, Attenuation},
        gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull},
        spi::{
            Mode,
            master::{Config as SpiConfig, Spi},
        },
        time::{Duration, Instant, Rate},
    };

    stack::paint();
    let peripherals = esp_hal::init(esp_hal::Config::default());
    esp_alloc::heap_allocator!(size: wifi::HEAP);
    // The scheduler runs from boot: esp-radio needs it, and its executor runs
    // this function. Everything but `wifi` stays blocking.
    {
        let timers = esp_hal::timer::timg::TimerGroup::new(peripherals.TIMG0);
        let ints =
            esp_hal::interrupt::software::SoftwareInterruptControl::new(peripherals.SW_INTERRUPT);
        esp_rtos::start(timers.timer0, ints.software_interrupt0);
    }
    let mut out = serial::Out::new(esp_hal::usb_serial_jtag::UsbSerialJtag::new(
        peripherals.USB_DEVICE,
    ));
    let mut flash = esp_storage::FlashStorage::new(peripherals.FLASH);
    let layout = boot::Layout::read(&mut flash);

    // The SD card shares the SPI clock and data lines; keep it deselected.
    let sd_cs = Output::new(peripherals.GPIO12, Level::High, OutputConfig::default());
    // 16 MHz, as the display driver this is ported from uses.
    let spi = Spi::new(
        peripherals.SPI2,
        SpiConfig::default()
            .with_frequency(Rate::from_mhz(16))
            .with_mode(Mode::_0),
    );
    let Ok(spi) = spi else {
        loop {
            let _ = writeln!(out, "error: SPI config");
            out.flush();
            esp_hal::delay::Delay::new().delay_millis(2000);
        }
    };
    let epd = epd::Epd::new(
        spi.with_sck(peripherals.GPIO8)
            .with_mosi(peripherals.GPIO10)
            .with_miso(peripherals.GPIO7),
        Output::new(peripherals.GPIO21, Level::High, OutputConfig::default()),
        Output::new(peripherals.GPIO4, Level::High, OutputConfig::default()),
        Output::new(peripherals.GPIO5, Level::High, OutputConfig::default()),
        Input::new(peripherals.GPIO6, InputConfig::default()),
    );
    let mut adc_config = AdcConfig::new();
    let bottom =
        adc_config.enable_pin_with_cal::<_, AdcCalBasic<_>>(peripherals.GPIO1, Attenuation::_11dB);
    let side =
        adc_config.enable_pin_with_cal::<_, AdcCalBasic<_>>(peripherals.GPIO2, Attenuation::_11dB);
    buttons::install(buttons::Buttons::new(
        Adc::new(peripherals.ADC1, adc_config),
        bottom,
        side,
        Input::new(
            peripherals.GPIO3,
            InputConfig::default().with_pull(Pull::Up),
        ),
    ));
    let mut dev = Device {
        layout,
        flash,
        epd,
        sd_cs,
        power: power::Power::new(peripherals.LPWR),
        wifi: peripherals.WIFI,
        // 100 kHz is plenty; the devices allow 400 kHz.
        i2c: esp_hal::i2c::master::I2c::new(
            peripherals.I2C0,
            esp_hal::i2c::master::Config::default().with_frequency(Rate::from_khz(100)),
        )
        .ok()
        .map(|i| i.with_sda(peripherals.GPIO20).with_scl(peripherals.GPIO0)),
        epd_ready: false,
        keep_picture: false,
    };

    if let Some(i2c) = dev.i2c.as_mut() {
        // Not used; the previous firmware may leave it running.
        rtc::imu_off(i2c);
    }
    let rev = esp_hal::efuse::chip_revision();
    let reset = esp_hal::system::reset_reason();
    let wake = esp_hal::system::wakeup_cause();
    // The long timer wake (see `deep_sleep`) only keeps the button wake
    // working: go straight back to sleep, the sleep screen still showing.
    if matches!(wake, esp_hal::system::SleepSource::Timer) {
        deep_sleep(&mut dev, &mut out, false);
    }
    let mut line = [0u8; LINE_MAX];
    let mut len = 0usize;
    let mut overflow = false;
    let mut count: u32 = 0;
    let mut commands: u32 = 0;
    let mut next = Instant::now();
    let mut home = home::Home::new();
    loop {
        let pressed = dev.key();
        home.tick(&mut dev, &mut out, pressed).await;
        if Instant::now() >= next {
            let uptime = Instant::now().duration_since_epoch();
            let _ = writeln!(
                out,
                "x3 hello {count}: {} {} on ESP32-C3 rev v{}.{}, up {} ms, boot {reset:?}/{wake:?}, cmd {commands}",
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION"),
                rev.major,
                rev.minor,
                uptime.as_millis(),
            );
            out.flush();
            count = count.wrapping_add(1);
            next = Instant::now() + Duration::from_millis(2000);
        }
        while let Some(byte) = out.read_byte() {
            dev.power.activity();
            if byte != b'\n' && byte != b'\r' {
                match line.get_mut(len) {
                    Some(slot) => {
                        *slot = byte;
                        len += 1;
                    }
                    None => overflow = true,
                }
                continue;
            }
            let command = if overflow { &[][..] } else { &line[..len] };
            if !command.is_empty() || overflow {
                commands = commands.wrapping_add(1);
                if command != b"sleep" {
                    dev.keep_picture = false;
                }
                if command == b"wifi" {
                    wifi::join(&mut dev, &mut out).await;
                } else if command == b"receive" {
                    receive::receive(&mut dev, &mut out).await;
                } else {
                    run(command, &mut dev, &mut out);
                }
                // A command may have used the screen; Home returns on a key.
                home.invalidate();
            }
            len = 0;
            overflow = false;
        }
        dev.nap(&mut out, 10);
    }
}

impl Device<'_> {
    /// Reads the buttons once: a new press, if there is one.
    pub fn key(&mut self) -> Option<Button> {
        buttons::key(&mut self.power)
    }

    /// Waits for the next press. `None` if serial input arrived first: the
    /// caller leaves, so the command loop can run it.
    pub fn next_key(&mut self, out: &mut serial::Out<'_>) -> Option<Button> {
        loop {
            if out.read_byte().is_some() {
                return None;
            }
            if let Some(b) = self.key() {
                return Some(b);
            }
            self.nap(out, 20);
        }
    }

    /// The answer to a question on the glass: Confirm is yes; Back or serial
    /// input is no. A press made while it was being drawn does not count.
    pub fn confirmed(&mut self, out: &mut serial::Out<'_>) -> bool {
        buttons::forget();
        loop {
            match self.next_key(out) {
                Some(Button::Confirm) => return true,
                None | Some(Button::Back) => return false,
                _ => {}
            }
        }
    }

    /// Waits about `ms` for the next button poll. Without a USB host this
    /// light-sleeps, turns the panel's charge pump off after a short idle,
    /// samples the gauge for `/X3/LOG.TXT` and deep-sleeps after a long one.
    pub fn nap(&mut self, out: &mut serial::Out<'_>, ms: u32) {
        let host = self.power.host();
        // Charge pump off after a short idle on USB too: a static image held
        // under drive for hours left a retained ghost and speckle that only
        // black/white cycles cleared (photos, 2026-11-02).
        if self.power.idle_us() > power::PANEL_OFF_US && self.epd.powered() {
            let _ = self.epd.power_off();
        }
        if host {
            if self.power.stretch.is_some() {
                self.log_idle(out, "usb");
            }
        } else {
            let now = self.power.now_us();
            if self.power.stretch.is_none() {
                let mah = self.i2c.as_mut().and_then(|i| rtc::gauge(i).remaining_mah);
                self.power.stretch = Some(power::Stretch {
                    start_us: now,
                    next_sample_us: now,
                    sum_ma: 0,
                    samples: 0,
                    start_mah: mah,
                    naps: 0,
                });
            }
            let idle = self.power.idle_us();
            // (Charge pump off is above, for USB and battery alike. Controller
            // deep sleep while running turned a resting image grey after
            // ~30 s, 2026-10-27, so only the pump goes off.)
            if let (Some(s), Some(i2c)) = (self.power.stretch.as_mut(), self.i2c.as_mut())
                && now >= s.next_sample_us
            {
                if let Some(ma) = rtc::current_ma(i2c) {
                    s.sum_ma += i64::from(ma);
                    s.samples += 1;
                }
                s.next_sample_us = now + power::SAMPLE_US;
            }
            if idle > power::DEEP_AFTER_US {
                self.log_idle(out, "deep");
                deep_sleep(self, out, true);
            }
        }
        self.power.nap(ms, host);
    }

    /// Appends one `idle` line for the stretch of sleeping that just ended.
    fn log_idle(&mut self, out: &mut serial::Out<'_>, end: &str) {
        let Some(s) = self.power.stretch.take() else {
            return;
        };
        let secs = self.power.now_us().saturating_sub(s.start_us) / 1_000_000;
        let mah = self.i2c.as_mut().and_then(|i| rtc::gauge(i).remaining_mah);
        let when = self.i2c.as_mut().and_then(rtc::read);
        let mut line = Line::default();
        let _ = match when {
            Some(t) => write!(line, "{t}"),
            None => write!(line, "-"),
        };
        let _ = write!(line, " idle s={secs} naps={} samples={}", s.naps, s.samples);
        if s.samples > 0 {
            let _ = write!(line, " mean_ma={}", s.sum_ma / s.samples);
        }
        let _ = writeln!(line, " mah={:?}>{:?} end={end}", s.start_mah, mah);
        let _ = write!(out, "power: {}", line.as_str());
        if let Err(e) = sd::append_x3_file(
            self.epd.bus(),
            &mut self.sd_cs,
            "LOG.TXT",
            line.as_str().as_bytes(),
            12 * 1024,
        ) {
            let _ = writeln!(out, "power: /X3/LOG.TXT: {e}");
        }
    }
}

/// A short log line built without the heap.
struct Line {
    buf: [u8; 192],
    len: usize,
}

impl Default for Line {
    fn default() -> Self {
        Self {
            buf: [0; 192],
            len: 0,
        }
    }
}

impl Line {
    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl core::fmt::Write for Line {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let end = self.len + s.len();
        let dst = self.buf.get_mut(self.len..end).ok_or(core::fmt::Error)?;
        dst.copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

fn run(command: &[u8], dev: &mut Device<'_>, out: &mut serial::Out<'_>) {
    use x3_core::panel::Pattern;
    // `drill TOKEN` and `drill off` swap the companion for a test one.
    if let Some(arg) = command.strip_prefix(b"drill ") {
        receive::drill(dev, out, core::str::from_utf8(arg).unwrap_or(""));
        return;
    }
    match command {
        b"sleep" => deep_sleep(dev, out, true),
        b"log" => receive::print_log(dev, out),
        b"tokens" => tokens::browse(dev, out),
        b"check" => library::check(dev, out),
        b"library" => {
            if ensure_epd(dev, out) {
                match reader_style() {
                    Some(style) => {
                        let bar = home::Bar::read(dev);
                        library::run(dev, out, &style, &bar, library::Open::List)
                    }
                    None => {
                        let _ = writeln!(out, "library: bad built-in font");
                    }
                }
            }
        }
        b"help" => {
            let _ = writeln!(out, "{HELP}");
        }
        b"status" => status(dev, out),
        b"switch" => switch_firmware(dev, out),
        b"capture on" => {
            capture::set(true);
            let _ = writeln!(out, "capture: on");
        }
        b"capture off" => {
            capture::set(false);
            let _ = writeln!(out, "capture: off");
        }
        b"buttons" => watch_buttons(out),
        b"keys" => watch_keys(dev, out),
        b"sd probe" => {
            let r = sd::probe(dev.epd.bus(), &mut dev.sd_cs, out);
            let _ = writeln!(out, "sd probe: {r:?}");
        }
        b"i2c scan" | b"time" | b"battery" => match dev.i2c.as_mut() {
            Some(i2c) if command == b"time" => rtc::show(i2c, out),
            Some(i2c) if command == b"battery" => rtc::battery(i2c, out),
            Some(i2c) => rtc::scan(i2c, out),
            None => {
                let _ = writeln!(out, "error: I2C config");
            }
        },
        _ if command.starts_with(b"time set ") => {
            match (
                dev.i2c.as_mut(),
                x3_core::rtc::DateTime::parse(&command[9..]),
            ) {
                (Some(i2c), Some(t)) => {
                    let r = rtc::set(i2c, &t);
                    let _ = writeln!(out, "time set {t}: {r:?}");
                    rtc::show(i2c, out);
                }
                (None, _) => {
                    let _ = writeln!(out, "error: I2C config");
                }
                (_, None) => {
                    let _ = writeln!(out, "time set: use YYYY-MM-DD HH:MM:SS");
                }
            }
        }
        _ if command.starts_with(b"decks") => {
            let args = core::str::from_utf8(&command[5..]).unwrap_or("");
            decks::command(dev, out, args);
        }
        _ if command.starts_with(b"counts ") => {
            let args = core::str::from_utf8(&command[7..]).unwrap_or("");
            tokens::test_strip(dev, out, args);
        }
        _ if command.starts_with(b"sd test ") => {
            let mib = core::str::from_utf8(&command[8..])
                .ok()
                .and_then(|n| n.parse::<u32>().ok())
                .unwrap_or(0);
            let _ = writeln!(out, "sd test {mib} MiB in /X3TEST/");
            out.flush();
            let r = sd::write_test(dev.epd.bus(), &mut dev.sd_cs, mib, out);
            let _ = writeln!(out, "sd test: {r:?}");
        }
        _ => match command.strip_prefix(b"display ").and_then(Pattern::parse) {
            Some(p) => {
                if ensure_epd(dev, out) {
                    let r = dev.epd.full(&p);
                    let _ = writeln!(out, "display {p:?} (full): {r:?}");
                }
            }
            None => {
                let _ = writeln!(out, "unknown command; {HELP}");
            }
        },
    }
    out.flush();
}

/// Initialises the panel on first use and reports the BUSY level around it.
pub fn ensure_epd(dev: &mut Device<'_>, out: &mut serial::Out<'_>) -> bool {
    if dev.epd_ready {
        return true;
    }
    let before = dev.epd.busy_high();
    let r = dev.epd.init();
    let _ = writeln!(
        out,
        "panel init: {r:?} (BUSY high before {before}, after {})",
        dev.epd.busy_high()
    );
    out.flush();
    dev.epd_ready = r.is_ok();
    dev.epd_ready
}

/// Prints raw readings whenever one moves by more than 10 counts or the
/// power button changes, so each press shows as a line. Runs until any byte
/// arrives on serial (`x3cmd.py buttons 0` sends one on Ctrl+C).
fn watch_buttons(out: &mut serial::Out<'_>) {
    use esp_hal::time::Instant;
    let delay = esp_hal::delay::Delay::new();
    let start = Instant::now();
    let mut last = buttons::sample();
    let _ = writeln!(
        out,
        "buttons: idle {last:?}; press buttons, send any line to stop"
    );
    out.flush();
    let moved = |a: Option<u16>, b: Option<u16>| match (a, b) {
        (Some(a), Some(b)) => a.abs_diff(b) > 10,
        (a, b) => a.is_some() != b.is_some(),
    };
    while out.read_byte().is_none() {
        let s = buttons::sample();
        if moved(s.bottom, last.bottom)
            || moved(s.side, last.side)
            || s.power_pressed != last.power_pressed
        {
            let _ = writeln!(
                out,
                "{:>5} ms bottom {:?} side {:?} power {}",
                start.elapsed().as_millis(),
                s.bottom,
                s.side,
                if s.power_pressed { "down" } else { "up" }
            );
            out.flush();
            last = s;
        }
        delay.delay_millis(20);
    }
    let _ = writeln!(out, "buttons: done");
}

/// Decoded, debounced presses (one line each) until any byte arrives.
fn watch_keys(dev: &mut Device<'_>, out: &mut serial::Out<'_>) {
    use esp_hal::time::Instant;
    let delay = esp_hal::delay::Delay::new();
    let start = Instant::now();
    let mut presses: u32 = 0;
    let _ = writeln!(out, "keys: press buttons, send any line to stop");
    out.flush();
    while out.read_byte().is_none() {
        if let Some(b) = dev.key() {
            presses += 1;
            let _ = writeln!(
                out,
                "{:>6} ms press {presses}: {b:?}",
                start.elapsed().as_millis()
            );
            out.flush();
        }
        delay.delay_millis(20);
    }
    let _ = writeln!(out, "keys: done, {presses} presses");
}

fn status(dev: &mut Device<'_>, out: &mut serial::Out<'_>) {
    let layout = match &dev.layout {
        Ok(l) => l,
        Err(e) => {
            let _ = writeln!(out, "error: partition layout: {e:?}");
            return;
        }
    };
    match layout.entries(&mut dev.flash) {
        Ok(entries) => {
            for (i, e) in entries.iter().enumerate() {
                match e {
                    Some(e) => {
                        let _ = writeln!(
                            out,
                            "otadata[{i}]: seq {}, state {:#x}, crc {}",
                            e.seq,
                            e.state,
                            if e.crc_ok { "ok" } else { "BAD" }
                        );
                    }
                    None => {
                        let _ = writeln!(out, "otadata[{i}]: blank");
                    }
                }
            }
            match layout.booted_slot(&entries) {
                Some(s) => {
                    let _ = writeln!(out, "boots: ota_{s}");
                }
                None => {
                    let _ = writeln!(out, "boots: first app");
                }
            }
        }
        Err(e) => {
            let _ = writeln!(out, "error: {e:?}");
        }
    }
}

pub fn switch_firmware(dev: &mut Device<'_>, out: &mut serial::Out<'_>) {
    let layout = match &dev.layout {
        Ok(l) => l,
        Err(e) => {
            let _ = writeln!(out, "error: partition layout: {e:?}");
            return;
        }
    };
    let _ = writeln!(
        out,
        "switch firmware: switching to ota_{}",
        boot::OTHER_SLOT
    );
    out.flush();
    match layout.switch_to(&mut dev.flash, boot::OTHER_SLOT) {
        Ok(()) => {
            let _ = writeln!(out, "otadata written and verified; restarting");
            out.flush();
            esp_hal::delay::Delay::new().delay_millis(200);
            esp_hal::system::software_reset();
        }
        Err(e) => {
            let _ = writeln!(out, "error: {e:?}; nothing restarted");
        }
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    // Say where, straight into the USB serial FIFO (the normal writer
    // belongs to the main loop), then restart rather than hang silently.
    let mut line = Line::default();
    let _ = match info.location() {
        Some(l) => writeln!(line, "\npanic at {}:{}; restarting", l.file(), l.line()),
        None => writeln!(line, "\npanic; restarting"),
    };
    serial::panic_write(line.as_str().as_bytes());
    esp_hal::delay::Delay::new().delay_millis(500);
    esp_hal::system::software_reset()
}
