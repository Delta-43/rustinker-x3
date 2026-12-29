//! The buttons. The bottom four are a resistor ladder on GPIO1, the side two
//! on GPIO2 (both ADC1, 11 dB); power is GPIO3, pulled up, low when pressed.
//! Pins use esp-hal's basic offset calibration: without it the readings
//! carried a ~1636-count offset that pushed Back and Confirm past full scale
//! (test unit, 2026-10-27).
//!
//! There is one debouncer for the whole firmware, fed by the loops that wait
//! for a key and by the panel's busy wait. So a key that stays down never
//! counts twice, on whatever screen it ends up, and a press made during a
//! refresh is kept for the next `key`.
use core::cell::RefCell;
use esp_hal::time::{Duration, Instant};
use esp_hal::{
    Blocking,
    analog::adc::{Adc, AdcCalBasic, AdcChannel, AdcPin},
    delay::Delay,
    gpio::Input,
    peripherals::{ADC1, GPIO1, GPIO2},
};
use x3_core::buttons::{Button, Debouncer, decode};

/// The buttons, shared by the main loop and the panel's busy wait. The
/// ESP32-C3 has one core and no interrupt touches this, so only the main
/// task ever reaches it; the `RefCell` catches any re-entry.
struct Global(RefCell<Option<State>>);
// SAFETY: single core, used only from the main task, never from an interrupt.
unsafe impl Sync for Global {}

static GLOBAL: Global = Global(RefCell::new(None));

struct State {
    buttons: Buttons<'static>,
    debounce: Debouncer,
    /// The first press made while the panel was busy.
    waiting: Option<Button>,
    last_poll: Instant,
}

/// Hands the buttons over. Call once at start-up. What is down now does not
/// count: the Power press that woke the chip must not send it back to sleep.
pub fn install(mut buttons: Buttons<'static>) {
    let debounce = Debouncer::primed(buttons.sample().down());
    *GLOBAL.0.borrow_mut() = Some(State {
        buttons,
        debounce,
        waiting: None,
        last_poll: Instant::now(),
    });
}

/// One raw sample.
pub fn sample() -> Sample {
    let mut g = GLOBAL.0.borrow_mut();
    g.as_mut().map_or(Sample::NONE, |s| s.buttons.sample())
}

/// Reads the buttons once: a new press, if there is one. Anything held down
/// counts as activity.
pub fn key(power: &mut crate::power::Power<'_>) -> Option<Button> {
    let mut g = GLOBAL.0.borrow_mut();
    let s = g.as_mut()?;
    if let Some(b) = s.waiting.take() {
        power.activity();
        return Some(b);
    }
    let down = s.buttons.sample().down();
    if down.is_some() {
        power.activity();
    }
    s.debounce.feed(down)
}

/// Drops a press made during the last refresh. For a question that deletes
/// or starts something: the answer must come after it is on the glass.
pub fn forget() {
    if let Some(s) = GLOBAL.0.borrow_mut().as_mut() {
        s.waiting = None;
    }
}

/// Called from the panel's busy wait: every 10 ms, read the buttons and keep
/// the first new press.
pub fn wait_poll() {
    let mut g = GLOBAL.0.borrow_mut();
    let Some(s) = g.as_mut() else { return };
    if s.last_poll.elapsed() < Duration::from_millis(10) {
        return;
    }
    s.last_poll = Instant::now();
    let down = s.buttons.sample().down();
    let pressed = s.debounce.feed(down);
    s.waiting = s.waiting.or(pressed);
}

pub struct Buttons<'d> {
    adc: Adc<'d, ADC1<'d>, Blocking>,
    bottom: AdcPin<GPIO1<'d>, ADC1<'d>, AdcCalBasic<ADC1<'d>>>,
    side: AdcPin<GPIO2<'d>, ADC1<'d>, AdcCalBasic<ADC1<'d>>>,
    power: Input<'d>,
}

/// One sample: raw 12-bit counts (`None` if the ADC never finished) and the
/// power button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub bottom: Option<u16>,
    pub side: Option<u16>,
    pub power_pressed: bool,
}

impl Sample {
    const NONE: Self = Self {
        bottom: None,
        side: None,
        power_pressed: false,
    };

    /// The button that is down, if any.
    pub fn down(&self) -> Option<Button> {
        decode(self.bottom, self.side, self.power_pressed)
    }
}

impl<'d> Buttons<'d> {
    pub fn new(
        adc: Adc<'d, ADC1<'d>, Blocking>,
        bottom: AdcPin<GPIO1<'d>, ADC1<'d>, AdcCalBasic<ADC1<'d>>>,
        side: AdcPin<GPIO2<'d>, ADC1<'d>, AdcCalBasic<ADC1<'d>>>,
        power: Input<'d>,
    ) -> Self {
        Self {
            adc,
            bottom,
            side,
            power,
        }
    }

    /// One reading per ladder.
    pub fn sample(&mut self) -> Sample {
        Sample {
            bottom: read(&mut self.adc, &mut self.bottom),
            side: read(&mut self.adc, &mut self.side),
            power_pressed: self.power.is_low(),
        }
    }
}

/// esp-hal notes the ADC can miss a one-shot start that comes too soon after
/// the last conversion, which returned stale values from the other channel.
/// So: 20 µs gaps, and the first conversion after switching is discarded.
fn read<'d, P: AdcChannel>(
    adc: &mut Adc<'d, ADC1<'d>, Blocking>,
    pin: &mut AdcPin<P, ADC1<'d>, AdcCalBasic<ADC1<'d>>>,
) -> Option<u16> {
    let mut value = None;
    for _ in 0..2 {
        Delay::new().delay_micros(20);
        value = (0..10_000).find_map(|_| adc.read_oneshot(pin).ok());
    }
    value
}
