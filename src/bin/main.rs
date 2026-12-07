use anyhow::Result;
use esp_idf_hal::delay::{BLOCK, FreeRtos, TickType};
use esp_idf_hal::gpio::*;
use esp_idf_hal::i2c::*;
use esp_idf_hal::peripherals::Peripherals;
use esp_idf_hal::rmt::{
    PinState, Pulse, RmtChannel, Symbol, TxChannelDriver,
    config::{TransmitConfig, TxChannelConfig},
    encoder::{BytesEncoder, BytesEncoderConfig},
};
use esp_idf_hal::task::notification::Notification;
use esp_idf_hal::units::*;
use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::nvs::{EspDefaultNvsPartition, EspNvs};
use esp32_nimble::{BLEAdvertisementData, BLEDevice, BLEHIDDevice, enums::*};
use std::cell::RefCell;
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use embedded_graphics::{
    mono_font::{
        MonoTextStyle, MonoTextStyleBuilder,
        ascii::{FONT_6X10, FONT_8X13},
    },
    pixelcolor::BinaryColor,
    prelude::*,
    primitives::{Line, PrimitiveStyle, Rectangle},
    text::{Alignment, Text},
};
use sh1106::displayrotation::DisplayRotation;
use sh1106::displaysize::DisplaySize;
use sh1106::interface::DisplayInterface;
use sh1106::mode::displaymode::DisplayModeTrait;
use sh1106::prelude::GraphicsMode;
use sh1106::properties::DisplayProperties;

mod config {
    use std::time::Duration;
    // ESP32-H2 EXT1 wakeup GPIOs are RTC IOs 7-14.
    pub const KEY1_GPIO: u32 = 13;
    pub const KEY2_GPIO: u32 = 11;
    pub const KEY3_GPIO: u32 = 12;
    pub const OLED_I2C_ADDR: u8 = 0x3C;

    // Deep sleep only when Idle (not Connected). Keep BLE alive in automatic light sleep.
    pub const INACTIVITY_TIMEOUT: Duration = Duration::from_secs(300); // 5 minutes
    pub const DISPLAY_TIMEOUT: Duration = Duration::from_secs(15); // 15 seconds
    pub const PAIRING_HOLD_DURATION: Duration = Duration::from_secs(5);
    pub const MODE_HOLD_DURATION: Duration = Duration::from_secs(5);
    pub const KEY_FLASH_DURATION: Duration = Duration::from_millis(80);
    pub const SPLASH_DURATION_MS: u32 = 600;

    // BLE advertising & wakeup replay tuning
    pub const FAST_ADV_DURATION: Duration = Duration::from_secs(30);
    pub const ADV_FAST_MIN: u16 = 32; // 20ms (0.625ms units)
    pub const ADV_FAST_MAX: u16 = 48; // 30ms
    pub const ADV_SLOW_MIN: u16 = 244; // 152.5ms (Apple guideline)
    pub const ADV_SLOW_MAX: u16 = 338; // 211.25ms
    pub const WAKEUP_REPLAY_AUTH_DELAY: Duration = Duration::from_millis(80);
    pub const WAKEUP_REPLAY_TIMEOUT: Duration = Duration::from_secs(3);
    pub const SECURITY_INITIATE_DELAY: Duration = Duration::from_millis(500);
    pub const AUTH_TIMEOUT: Duration = Duration::from_secs(8);

    pub const KEY_ENTER: u8 = 0x28; // Enter / Return
    pub const KEY_ESC: u8 = 0x29; // Escape
    // Keep onboard WS2812 dim — full white is a noticeable battery drain.
    pub const LED_KEY_WHITE: u8 = 48;
    pub const LED_PAIRING_BLUE: u8 = 40;
}

/// Consecutive brownout/power-glitch resets stored in RTC slow memory across deep sleep.
#[unsafe(link_section = ".rtc.data")]
static BROWNOUT_STREAK: AtomicU32 = AtomicU32::new(0);

/// Shared I2C display interface allowing direct hardware power-off/on commands
/// alongside `sh1106::GraphicsMode`.
struct SharedI2cInterface<'a> {
    i2c: Rc<RefCell<I2cDriver<'a>>>,
    addr: u8,
}

impl DisplayInterface for SharedI2cInterface<'_> {
    type Error = esp_idf_hal::sys::EspError;

    fn init(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }

    fn send_commands(&mut self, cmds: &[u8]) -> Result<(), Self::Error> {
        let mut writebuf = [0u8; 8];
        writebuf[1..=cmds.len()].copy_from_slice(cmds);
        let timeout = TickType::new_millis(100).ticks();
        self.i2c
            .borrow_mut()
            .write(self.addr, &writebuf[..=cmds.len()], timeout)
    }

    fn send_data(&mut self, buf: &[u8]) -> Result<(), Self::Error> {
        const CHUNKLEN: usize = 128;
        const BUFLEN: usize = CHUNKLEN + 1;
        if buf.is_empty() {
            return Ok(());
        }
        let timeout = TickType::new_millis(100).ticks();
        let mut writebuf = [0u8; BUFLEN];
        writebuf[0] = 0x40;
        let mut i2c = self.i2c.borrow_mut();
        for chunk in buf.chunks(CHUNKLEN) {
            writebuf[1..=chunk.len()].copy_from_slice(chunk);
            i2c.write(self.addr, &writebuf[..=chunk.len()], timeout)?;
        }
        Ok(())
    }
}

fn oled_power_off(i2c: &Rc<RefCell<I2cDriver<'_>>>) {
    let timeout = TickType::new_millis(100).ticks();
    let mut bus = i2c.borrow_mut();
    // 0xAE: Display OFF, 0xAD 0x8A: DC-DC charge pump OFF (< 10 uA)
    let _ = bus.write(config::OLED_I2C_ADDR, &[0x00, 0xAE], timeout);
    let _ = bus.write(config::OLED_I2C_ADDR, &[0x00, 0xAD, 0x8A], timeout);
}

fn oled_power_on(i2c: &Rc<RefCell<I2cDriver<'_>>>) {
    let timeout = TickType::new_millis(100).ticks();
    let mut bus = i2c.borrow_mut();
    // 0xAD 0x8B: DC-DC charge pump ON, 0xAF: Display ON
    let _ = bus.write(config::OLED_I2C_ADDR, &[0x00, 0xAD, 0x8B], timeout);
    let _ = bus.write(config::OLED_I2C_ADDR, &[0x00, 0xAF], timeout);
}

/// Blue heartbeat envelope: double-beat then rest, period 1.2s.
fn pairing_heartbeat_level(elapsed_ms: u128) -> u8 {
    let t = (elapsed_ms % 1200) as u32;
    let peak = config::LED_PAIRING_BLUE as u32;
    let envelope = |phase: u32, width: u32| -> u32 {
        if phase >= width {
            return 0;
        }
        // Triangle pulse
        let half = width / 2;
        if phase < half {
            phase * peak / half
        } else {
            (width - phase) * peak / half
        }
    };
    let level = match t {
        0..=149 => envelope(t, 150),
        150..=249 => 0,
        250..=369 => envelope(t - 250, 120) * 7 / 10, // softer second beat
        _ => 0,
    };
    level as u8
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Rgb {
    r: u8,
    g: u8,
    b: u8,
}

impl Rgb {
    const OFF: Self = Self { r: 0, g: 0, b: 0 };
    const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }
}

/// Minimal single-pixel WS2812 RMT driver that disables the RMT TX channel
/// immediately after each transfer so ESP-IDF releases its `ESP_PM_CPU_FREQ_MAX`
/// lock and automatic light sleep / DFS can engage.
struct RgbLed<'d> {
    tx: TxChannelDriver<'d>,
    encoder: BytesEncoder,
}

impl<'d> RgbLed<'d> {
    fn new(pin: impl OutputPin + 'd) -> Result<Self> {
        let pin_num = pin.pin();
        let resolution: Hertz = 10u32.MHz().into();
        let tx_config = TxChannelConfig {
            resolution,
            ..Default::default()
        };
        let tx = TxChannelDriver::new(pin, &tx_config)?;

        // Keep WS2812 DIN pulled low when CONFIG_PM_SLP_DISABLE_GPIO disables
        // digital output drivers during light sleep.
        unsafe {
            esp_idf_sys::gpio_set_pull_mode(
                pin_num as _,
                esp_idf_sys::gpio_pull_mode_t_GPIO_PULLDOWN_ONLY,
            );
        }

        let encoder = BytesEncoder::with_config(&BytesEncoderConfig {
            bit0: Symbol::new(
                Pulse::new_with_duration(resolution, PinState::High, Duration::from_nanos(400))?,
                Pulse::new_with_duration(resolution, PinState::Low, Duration::from_nanos(850))?,
            ),
            bit1: Symbol::new(
                Pulse::new_with_duration(resolution, PinState::High, Duration::from_nanos(800))?,
                Pulse::new_with_duration(resolution, PinState::Low, Duration::from_nanos(450))?,
            ),
            msb_first: true,
            ..Default::default()
        })?;

        Ok(Self { tx, encoder })
    }

    fn set(&mut self, color: Rgb) {
        // WS2812 expects GRB byte order.
        let grb = [color.g, color.r, color.b];
        let _ = self
            .tx
            .send_and_wait(&mut self.encoder, &grb, &TransmitConfig::default());
        if self.tx.is_enabled() {
            let _ = self.tx.disable();
        }
    }
}

/// RAII wrapper around an ESP-IDF power-management lock with idempotent acquire/release.
struct PmLock {
    handle: esp_idf_sys::esp_pm_lock_handle_t,
    held: bool,
}

impl PmLock {
    fn new(
        lock_type: esp_idf_sys::esp_pm_lock_type_t,
        name: &'static std::ffi::CStr,
    ) -> Option<Self> {
        let mut handle: esp_idf_sys::esp_pm_lock_handle_t = std::ptr::null_mut();
        let rc =
            unsafe { esp_idf_sys::esp_pm_lock_create(lock_type, 0, name.as_ptr(), &mut handle) };
        if rc == 0 && !handle.is_null() {
            Some(Self {
                handle,
                held: false,
            })
        } else {
            println!("Warning: esp_pm_lock_create failed: rc={}", rc);
            None
        }
    }

    fn set_held(&mut self, hold: bool) {
        if hold == self.held {
            return;
        }
        let rc = unsafe {
            if hold {
                esp_idf_sys::esp_pm_lock_acquire(self.handle)
            } else {
                esp_idf_sys::esp_pm_lock_release(self.handle)
            }
        };
        if rc == 0 {
            self.held = hold;
        }
    }
}

impl Drop for PmLock {
    fn drop(&mut self) {
        self.set_held(false);
        unsafe {
            let _ = esp_idf_sys::esp_pm_lock_delete(self.handle);
        }
    }
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum Key2Mode {
    Voice,
    Esc,
}

impl Key2Mode {
    pub fn label(&self) -> &'static str {
        match self {
            Key2Mode::Voice => "MIC",
            Key2Mode::Esc => "ESC",
        }
    }

    pub fn toggle(&self) -> Self {
        match self {
            Key2Mode::Voice => Key2Mode::Esc,
            Key2Mode::Esc => Key2Mode::Voice,
        }
    }

    pub fn to_u8(&self) -> u8 {
        match self {
            Key2Mode::Voice => 0,
            Key2Mode::Esc => 1,
        }
    }

    pub fn from_u8(val: u8) -> Self {
        match val {
            1 => Key2Mode::Esc,
            _ => Key2Mode::Voice,
        }
    }
}

mod hid {
    pub const REPORT_DESCRIPTOR: &[u8] = &[
        // Keyboard Report (ID 1)
        0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, 0x85, 0x01, 0x05, 0x07, 0x19, 0xe0, 0x29, 0xe7, 0x15,
        0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0x95, 0x01, 0x75, 0x08, 0x81, 0x01,
        0x05, 0x07, 0x19, 0x00, 0x29, 0x65, 0x15, 0x00, 0x25, 0x65, 0x75, 0x08, 0x95, 0x06, 0x81,
        0x00, 0xc0, // End Collection (keyboard)
        // Consumer Control Report (ID 2)
        // bit0: Voice Command (0xCF), bit1: Globe / AC Keyboard Layout Select (0x029D)
        0x05, 0x0c, 0x09, 0x01, 0xa1, 0x01, 0x85, 0x02, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95,
        0x02, 0x09, 0xcf, 0x0a, 0x9d, 0x02, 0x81, 0x02, 0x75, 0x01, 0x95, 0x06, 0x81, 0x03, 0xc0,
    ];

    pub fn create_keyboard_report(enter_pressed: bool, esc_pressed: bool) -> [u8; 8] {
        let mut report = [0u8; 8];
        let mut idx = 2;
        if enter_pressed {
            report[idx] = crate::config::KEY_ENTER;
            idx += 1;
        }
        if esc_pressed {
            report[idx] = crate::config::KEY_ESC;
        }
        report
    }

    pub fn create_consumer_report(globe_pressed: bool, voice_pressed: bool) -> [u8; 1] {
        let mut bits = 0u8;
        if voice_pressed {
            bits |= 1 << 0; // Voice Command (0xCF)
        }
        if globe_pressed {
            bits |= 1 << 1; // Globe (0x029D)
        }
        [bits]
    }
}

#[derive(PartialEq, Clone, Copy, Debug)]
enum MachineState {
    Idle,
    Pairing,
    Connected,
}

fn main() -> Result<()> {
    esp_idf_sys::link_patches();

    let reset_reason = unsafe { esp_idf_sys::esp_reset_reason() };
    if reset_reason == esp_idf_sys::esp_reset_reason_t_ESP_RST_BROWNOUT
        || reset_reason == esp_idf_sys::esp_reset_reason_t_ESP_RST_PWR_GLITCH
    {
        // Enter deep-sleep hibernation immediately before BLE/OLED inrush can
        // trigger another brownout reset loop.
        let streak = BROWNOUT_STREAK.fetch_add(1, Ordering::Relaxed) + 1;
        if streak == 1
            && let Ok(peripherals) = Peripherals::take()
        {
            let i2c_config = I2cConfig::new().baudrate(400u32.kHz().into());
            if let Ok(i2c_driver) = I2cDriver::new(
                peripherals.i2c0,
                peripherals.pins.gpio4,
                peripherals.pins.gpio5,
                &i2c_config,
            ) {
                let i2c_shared = Rc::new(RefCell::new(i2c_driver));
                oled_power_off(&i2c_shared);
            }
        }
        unsafe {
            // Only arm wakeup for keys currently reading HIGH so a stuck button
            // cannot re-trigger a boot loop.
            let mut safe_mask: u64 = 0;
            for pin in [config::KEY1_GPIO, config::KEY2_GPIO, config::KEY3_GPIO] {
                if esp_idf_sys::gpio_get_level(pin as _) != 0 {
                    safe_mask |= 1 << pin;
                }
            }
            if safe_mask != 0 {
                esp_idf_sys::esp_sleep_enable_ext1_wakeup(
                    safe_mask,
                    esp_idf_sys::esp_sleep_ext1_wakeup_mode_t_ESP_EXT1_WAKEUP_ANY_LOW,
                );
            } else {
                esp_idf_sys::esp_sleep_disable_wakeup_source(
                    esp_idf_sys::esp_sleep_source_t_ESP_SLEEP_WAKEUP_ALL,
                );
            }
            esp_idf_sys::esp_deep_sleep_start();
        }
    }

    esp_idf_svc::log::EspLogger::initialize_default();

    // Suppress verbose NimBLE/GATT info logs
    unsafe {
        let tag = std::ffi::CString::new("NimBLE").unwrap();
        esp_idf_sys::esp_log_level_set(tag.as_ptr(), esp_idf_sys::esp_log_level_t_ESP_LOG_WARN);
    }

    // Configure Dynamic Frequency Scaling (32–96 MHz) + Automatic Light Sleep
    let pm_config = esp_idf_sys::esp_pm_config_t {
        max_freq_mhz: 96,
        min_freq_mhz: 32,
        light_sleep_enable: true,
    };
    let pm_err = unsafe { esp_idf_sys::esp_pm_configure(&pm_config as *const _ as *const _) };
    if pm_err != 0 {
        println!("Warning: esp_pm_configure failed with {}", pm_err);
    }

    let is_deepsleep_wakeup = reset_reason == esp_idf_sys::esp_reset_reason_t_ESP_RST_DEEPSLEEP;

    // Check wakeup cause before taking peripherals (must be called early)
    let wakeup_gpio_status: u64 = unsafe {
        let cause = esp_idf_sys::esp_sleep_get_wakeup_cause();
        if cause == esp_idf_sys::esp_sleep_source_t_ESP_SLEEP_WAKEUP_EXT1 {
            esp_idf_sys::esp_sleep_get_ext1_wakeup_status()
        } else {
            0
        }
    };
    let wakeup_pending: Option<(bool, bool, bool)> = if wakeup_gpio_status != 0 {
        Some((
            (wakeup_gpio_status & (1 << config::KEY1_GPIO)) != 0,
            (wakeup_gpio_status & (1 << config::KEY2_GPIO)) != 0,
            (wakeup_gpio_status & (1 << config::KEY3_GPIO)) != 0,
        ))
    } else {
        None
    };

    let peripherals = Peripherals::take().unwrap();
    let _sysloop = EspSystemEventLoop::take()?;
    let nvs_default = EspDefaultNvsPartition::take()?;
    let mut nvs = match EspNvs::new(nvs_default, "config", true) {
        Ok(nvs) => Some(nvs),
        Err(e) => {
            println!("Failed to initialize NVS: {:?}", e);
            None
        }
    };

    let mut key2_mode = if let Some(nvs) = &nvs {
        match nvs.get_u8("k2_mode") {
            Ok(Some(val)) => Key2Mode::from_u8(val),
            Ok(None) => Key2Mode::Voice,
            Err(e) => {
                println!("Failed to read k2_mode from NVS: {:?}", e);
                Key2Mode::Voice
            }
        }
    } else {
        Key2Mode::Voice
    };
    println!("Initial Key 2 Mode: {:?}", key2_mode);

    // Notification primitive for interrupt-driven idle / automatic light sleep
    let notification = Notification::new();
    let notifier = notification.notifier();

    // GPIO Setup (RTC-capable pins required for deep-sleep EXT1 & light-sleep GPIO wakeup)
    let mut key1 = PinDriver::input(peripherals.pins.gpio13, Pull::Up)?;
    let mut key2 = PinDriver::input(peripherals.pins.gpio11, Pull::Up)?;
    let mut key3 = PinDriver::input(peripherals.pins.gpio12, Pull::Up)?;

    key1.set_interrupt_type(InterruptType::LowLevel)?;
    key2.set_interrupt_type(InterruptType::LowLevel)?;
    key3.set_interrupt_type(InterruptType::LowLevel)?;

    let n1 = notifier.clone();
    unsafe {
        key1.subscribe(move || {
            n1.notify_and_yield(NonZeroU32::new(1).unwrap());
        })?;
    }
    let n2 = notifier.clone();
    unsafe {
        key2.subscribe(move || {
            n2.notify_and_yield(NonZeroU32::new(1).unwrap());
        })?;
    }
    let n3 = notifier.clone();
    unsafe {
        key3.subscribe(move || {
            n3.notify_and_yield(NonZeroU32::new(1).unwrap());
        })?;
    }

    unsafe {
        esp_idf_sys::esp_sleep_enable_gpio_wakeup();
    }

    // Onboard WS2812 RGB LED (ESP32-H2 SuperMini -> GPIO8)
    let mut rgb_led = RgbLed::new(peripherals.pins.gpio8)?;
    rgb_led.set(Rgb::OFF);

    // BLE Setup BEFORE OLED so advertising starts immediately on deep-sleep wakeup
    // and RF calibration inrush does not overlap with OLED charge-pump startup.
    let _ = BLEDevice::set_device_name("Rusty-Balcon");
    let device = BLEDevice::take();
    let _ = device.set_power(PowerType::Default, PowerLevel::P3);
    let _ = device.set_power(PowerType::Advertising, PowerLevel::P3);
    device
        .security()
        .set_auth(AuthReq::Bond | AuthReq::Sc)
        .set_io_cap(SecurityIOCap::NoInputNoOutput)
        .resolve_rpa();

    let server = device.get_server();
    server.advertise_on_disconnect(false);

    let mut hid = BLEHIDDevice::new(server);
    hid.manufacturer("Rusty-Balcon Team");
    hid.pnp(0x02, 0x05ac, 0x820a, 0x0210); // Apple Magic Keyboard mock
    hid.hid_info(0x00, 0x01); // HID v1.11, country=0, RemoteWake
    hid.report_map(hid::REPORT_DESCRIPTOR);
    hid.set_battery_level(100);

    let keyboard_report = hid.input_report(1);
    let consumer_report = hid.input_report(2);

    let server_arc = Arc::new(Mutex::new(MachineState::Idle));
    let auth_ready = Arc::new(AtomicBool::new(false));
    let conn_gen = Arc::new(AtomicU32::new(0));
    let disc_gen = Arc::new(AtomicU32::new(0));

    let n_kb_sub = notifier.clone();
    keyboard_report.lock().on_subscribe(move |_, desc, sub| {
        println!(
            "HID keyboard subscribe: {:?} ({:?})",
            sub,
            desc.id_address()
        );
        unsafe {
            n_kb_sub.notify_and_yield(NonZeroU32::new(1).unwrap());
        }
    });

    let n_cons_sub = notifier.clone();
    consumer_report.lock().on_subscribe(move |_, desc, sub| {
        println!(
            "HID consumer subscribe: {:?} ({:?})",
            sub,
            desc.id_address()
        );
        unsafe {
            n_cons_sub.notify_and_yield(NonZeroU32::new(1).unwrap());
        }
    });

    let server_arc_clone = server_arc.clone();
    let auth_ready_conn = auth_ready.clone();
    let conn_gen_conn = conn_gen.clone();
    let n_conn = notifier.clone();
    server.on_connect(move |_server, desc| {
        println!("BLE Connected: {:?}", desc);
        auth_ready_conn.store(desc.encrypted(), Ordering::Release);
        conn_gen_conn.fetch_add(1, Ordering::Release);
        {
            let mut s = server_arc_clone.lock().unwrap();
            *s = MachineState::Connected;
        }
        unsafe {
            n_conn.notify_and_yield(NonZeroU32::new(1).unwrap());
        }
    });

    let server_arc_clone2 = server_arc.clone();
    let auth_ready_disc = auth_ready.clone();
    let disc_gen_disc = disc_gen.clone();
    let n_disc = notifier.clone();
    server.on_disconnect(move |desc, reason| {
        println!("BLE Disconnected: {:?}, reason: {:?}", desc, reason);
        auth_ready_disc.store(false, Ordering::Release);
        disc_gen_disc.fetch_add(1, Ordering::Release);
        {
            let mut s = server_arc_clone2.lock().unwrap();
            if *s != MachineState::Pairing {
                *s = MachineState::Idle;
            }
        }
        unsafe {
            n_disc.notify_and_yield(NonZeroU32::new(1).unwrap());
        }
    });

    let auth_ready_cb = auth_ready.clone();
    let n_auth = notifier.clone();
    server.on_authentication_complete(move |server, desc, res| {
        if res.is_ok() && desc.encrypted() {
            println!("BLE Auth Complete: {:?}, id={:?}", desc, desc.id_address());
            auth_ready_cb.store(true, Ordering::Release);
            // 15ms interval with slave latency 30 (~465ms idle wake period, zero keypress latency)
            if let Err(e) = server.update_conn_params(desc.conn_handle(), 12, 12, 30, 400) {
                println!("Failed to update conn params: {:?}", e);
            }
            unsafe {
                n_auth.notify_and_yield(NonZeroU32::new(1).unwrap());
            }
        } else {
            println!("BLE Auth Failed: res={:?}, desc={:?}", res, desc);
            auth_ready_cb.store(false, Ordering::Release);
            let _ = server.disconnect(desc.conn_handle());
            unsafe {
                n_auth.notify_and_yield(NonZeroU32::new(1).unwrap());
            }
        }
    });

    let advertising = device.get_advertising();
    let mut ad_data = BLEAdvertisementData::new();
    ad_data
        .name("Rusty-Balcon")
        .appearance(0x03C1) // Keyboard
        .add_service_uuid(esp32_nimble::utilities::BleUuid::from_uuid16(0x1812));
    {
        let mut adv = advertising.lock();
        adv.set_data(&mut ad_data)?;
        adv.min_interval(config::ADV_FAST_MIN)
            .max_interval(config::ADV_FAST_MAX);
        println!("Starting fast advertising on boot...");
        if let Err(e) = adv.start() {
            println!("Failed to start advertising: {:?}", e);
        }
    }

    // I2C & Display Setup (400 kHz fast mode, initialized after BLE advertising starts)
    let sda = peripherals.pins.gpio4;
    let scl = peripherals.pins.gpio5;
    let i2c_config = I2cConfig::new().baudrate(400u32.kHz().into());
    let i2c_driver = I2cDriver::new(peripherals.i2c0, sda, scl, &i2c_config)?;
    let i2c_shared = Rc::new(RefCell::new(i2c_driver));
    let display_props = DisplayProperties::new(
        SharedI2cInterface {
            i2c: i2c_shared.clone(),
            addr: config::OLED_I2C_ADDR,
        },
        DisplaySize::Display128x64,
        DisplayRotation::Rotate0,
    );
    let mut display: GraphicsMode<_> = DisplayModeTrait::new(display_props);

    display.init().unwrap_or_else(|e| {
        println!("Display init error: {:?}", e);
    });
    let _ = display.set_contrast(0x10); // Dim the display to save power
    if !is_deepsleep_wakeup {
        display.clear();
        let welcome_style = MonoTextStyle::new(&FONT_8X13, BinaryColor::On);
        let tag_style = MonoTextStyle::new(&FONT_6X10, BinaryColor::On);

        let _ = Text::with_alignment(
            "RUSTY BALCON",
            Point::new(64, 30),
            welcome_style,
            Alignment::Center,
        )
        .draw(&mut display);
        let _ = Text::with_alignment(
            env!("GIT_TAG"),
            Point::new(64, 45),
            tag_style,
            Alignment::Center,
        )
        .draw(&mut display);
        let _ = display.flush();
        FreeRtos::delay_ms(config::SPLASH_DURATION_MS);
    }

    // Boot survived initialization without brownout
    BROWNOUT_STREAK.store(0, Ordering::Relaxed);

    let mut state = MachineState::Idle;

    let mut last_activity = Instant::now();
    let mut idle_since = Instant::now();
    let mut fast_advertising = true;
    let mut pairing_hold_start: Option<Instant> = None;
    let mut mode_hold_start: Option<Instant> = None;
    let mut mode_hold_triggered = false;
    let mut mode_toast_until: Option<Instant> = None;
    let mut last_display_state = (
        MachineState::Idle,
        true,
        true,
        true,
        Key2Mode::Voice,
        true,
        false,
        false,
    ); // Force initial draw
    let mut last_kb_report = [0u8; 8];
    let mut last_cons_report = [0u8; 1];
    let mut display_is_on = true;
    let blink_timer = Instant::now();
    let mut wakeup_key_to_send = wakeup_pending; // pending key from deep sleep wakeup
    let mut connect_time: Option<Instant> = None; // time of last BLE connection
    let mut prev_any_key = false;
    let mut key_flash_until: Option<Instant> = None;
    let mut last_led_color = Rgb::OFF;
    let mut sec_pm_lock = PmLock::new(
        esp_idf_sys::esp_pm_lock_type_t_ESP_PM_CPU_FREQ_MAX,
        c"ble_sec",
    );
    let mut last_conn_gen: u32 = 0;
    let mut last_disc_gen: u32 = 0;
    let mut security_initiated = false;
    let mut auth_disconnect_sent = false;

    loop {
        let now = Instant::now();
        let k1_p = key1.is_low();
        let k2_p = key2.is_low();
        let k3_p = key3.is_low();

        let cur_conn_gen = conn_gen.load(Ordering::Acquire);
        let cur_disc_gen = disc_gen.load(Ordering::Acquire);
        let new_state = *server_arc.lock().unwrap();
        let conn_changed = cur_conn_gen != last_conn_gen;
        let disc_changed = cur_disc_gen != last_disc_gen;

        if new_state != state || conn_changed || disc_changed {
            if new_state != state {
                println!("State changed: {:?} -> {:?}", state, new_state);
            }
            if new_state == MachineState::Connected
                && (state != MachineState::Connected || conn_changed)
            {
                connect_time = Some(now);
                fast_advertising = false;
                security_initiated = false;
                auth_disconnect_sent = false;
            } else if new_state == MachineState::Idle
                && (state != MachineState::Idle || disc_changed)
            {
                idle_since = now;
                connect_time = None;
                security_initiated = false;
                auth_disconnect_sent = false;
                fast_advertising = true;
                let mut adv = advertising.lock();
                let _ = adv.stop();
                adv.min_interval(config::ADV_FAST_MIN)
                    .max_interval(config::ADV_FAST_MAX);
                if let Err(e) = adv.start() {
                    println!("Failed to restart fast advertising: {:?}", e);
                }
            } else if new_state == MachineState::Pairing && disc_changed {
                connect_time = None;
                security_initiated = false;
                auth_disconnect_sent = false;
                fast_advertising = true;
                let mut adv = advertising.lock();
                let _ = adv.stop();
                adv.min_interval(config::ADV_FAST_MIN)
                    .max_interval(config::ADV_FAST_MAX);
                if let Err(e) = adv.start() {
                    println!("Failed to restart pairing advertising: {:?}", e);
                }
            }
            state = new_state;
            last_conn_gen = cur_conn_gen;
            last_disc_gen = cur_disc_gen;
        }

        if k1_p || k2_p || k3_p {
            last_activity = now;
        }

        // White flash on any key press edge (same for all keys)
        let any_key = k1_p || k2_p || k3_p;
        if any_key && !prev_any_key {
            key_flash_until = Some(now + config::KEY_FLASH_DURATION);
        }
        prev_any_key = any_key;

        // Status LED: key flash > pairing heartbeat > off
        let led_color = if key_flash_until.is_some_and(|until| now < until) {
            let w = config::LED_KEY_WHITE;
            Rgb::new(w, w, w)
        } else {
            key_flash_until = None;
            if state == MachineState::Pairing {
                let level = pairing_heartbeat_level(now.duration_since(blink_timer).as_millis());
                Rgb::new(0, 0, level)
            } else {
                Rgb::OFF
            }
        };
        // Heartbeat needs frequent writes; otherwise only update on change.
        let force_led_update = state == MachineState::Pairing && key_flash_until.is_none();
        if force_led_update || led_color != last_led_color {
            rgb_led.set(led_color);
            last_led_color = led_color;
        }

        // Relax advertising interval after 30s in Idle to save radio power
        if state == MachineState::Idle
            && fast_advertising
            && wakeup_key_to_send.is_none()
            && now.duration_since(idle_since) >= config::FAST_ADV_DURATION
        {
            println!("Switching to slow BLE advertising...");
            let mut adv = advertising.lock();
            let _ = adv.stop();
            adv.min_interval(config::ADV_SLOW_MIN)
                .max_interval(config::ADV_SLOW_MAX);
            if let Err(e) = adv.start() {
                println!("Failed to start slow advertising: {:?}", e);
            }
            fast_advertising = false;
        }

        // Deep sleep only when Idle + inactive. Stay awake (in light sleep) while Connected.
        if state == MachineState::Idle
            && now.duration_since(last_activity) >= config::INACTIVITY_TIMEOUT
        {
            println!("No activity for 5m while Idle. Entering deep sleep...");
            if let Some(lock) = &mut sec_pm_lock {
                lock.set_held(false);
            }
            let _ = advertising.lock().stop();
            rgb_led.set(Rgb::OFF);
            oled_power_off(&i2c_shared);
            FreeRtos::delay_ms(20);

            unsafe {
                for pin in [config::KEY1_GPIO, config::KEY2_GPIO, config::KEY3_GPIO] {
                    esp_idf_sys::gpio_wakeup_disable(pin as _);
                }
                // Wake on GPIO13 / GPIO11 / GPIO12 low (ESP32-H2 EXT1 / RTC IO 7-14)
                const WAKEUP_PIN_MASK: u64 =
                    (1 << config::KEY1_GPIO) | (1 << config::KEY2_GPIO) | (1 << config::KEY3_GPIO);
                esp_idf_sys::esp_sleep_enable_ext1_wakeup(
                    WAKEUP_PIN_MASK,
                    esp_idf_sys::esp_sleep_ext1_wakeup_mode_t_ESP_EXT1_WAKEUP_ANY_LOW,
                );
                esp_idf_sys::esp_deep_sleep_start();
            }
        }

        // Key 2 Mode Toggle (Hold Key 1 + Key 2 for 5s)
        if k1_p && k2_p && !k3_p {
            if !mode_hold_triggered {
                if let Some(start) = mode_hold_start {
                    if now.duration_since(start) >= config::MODE_HOLD_DURATION {
                        key2_mode = key2_mode.toggle();
                        println!("Key 2 Mode changed to: {:?}", key2_mode);
                        if let Some(nvs) = &mut nvs
                            && let Err(e) = nvs.set_u8("k2_mode", key2_mode.to_u8())
                        {
                            println!("Failed to save k2_mode to NVS: {:?}", e);
                        }
                        mode_hold_triggered = true;
                        mode_toast_until = Some(now + Duration::from_secs(2));
                        key_flash_until = Some(now + Duration::from_millis(300));

                        // Release any currently pressed key reports immediately
                        if state == MachineState::Connected {
                            keyboard_report.lock().set_value(&[0u8; 8]);
                            keyboard_report.lock().notify();
                            consumer_report.lock().set_value(&[0u8; 1]);
                            consumer_report.lock().notify();
                            last_kb_report = [0u8; 8];
                            last_cons_report = [0u8; 1];
                        }
                    }
                } else {
                    mode_hold_start = Some(now);
                }
            }
        } else {
            mode_hold_start = None;
            mode_hold_triggered = false;
        }

        // Pairing Toggle (Hold Key 1 + Key 3 for 5s)
        if k1_p && k3_p && !k2_p {
            if let Some(start) = pairing_hold_start {
                if now.duration_since(start) >= config::PAIRING_HOLD_DURATION
                    && state != MachineState::Pairing
                {
                    println!("Manual Pairing Start (Clearing all bonds)...");
                    {
                        let mut s = server_arc.lock().unwrap();
                        *s = MachineState::Pairing;
                    }
                    auth_ready.store(false, Ordering::Release);

                    let handles: Vec<u16> = server.connections().map(|d| d.conn_handle()).collect();
                    for h in &handles {
                        let _ = server.disconnect(*h);
                    }
                    if !handles.is_empty() {
                        for _ in 0..20 {
                            if server.connected_count() == 0 {
                                break;
                            }
                            FreeRtos::delay_ms(10);
                        }
                    }

                    unsafe {
                        esp_idf_sys::ble_store_clear();
                    }
                    {
                        let mut adv = advertising.lock();
                        let _ = adv.stop();
                        adv.min_interval(config::ADV_FAST_MIN)
                            .max_interval(config::ADV_FAST_MAX);
                        if let Err(e) = adv.start() {
                            println!("Failed to start pairing advertising: {:?}", e);
                        }
                    }
                    fast_advertising = true;
                    last_disc_gen = disc_gen.load(Ordering::Acquire);
                }
            } else {
                pairing_hold_start = Some(now);
            }
        } else {
            pairing_hold_start = None;
        }

        // Display Power Management
        let inactivity_duration = now.duration_since(last_activity);
        let is_mode_toast = mode_toast_until.is_some_and(|until| now < until);
        if !is_mode_toast {
            mode_toast_until = None;
        }
        let target_display_on = state == MachineState::Pairing
            || inactivity_duration < config::DISPLAY_TIMEOUT
            || is_mode_toast;

        let mut just_woke_display = false;
        if target_display_on != display_is_on {
            if target_display_on {
                // Force redraw BEFORE turning OLED charge pump back on to avoid stale pixel flash
                last_display_state = (
                    MachineState::Idle,
                    true,
                    true,
                    true,
                    Key2Mode::Voice,
                    true,
                    false,
                    false,
                );
                just_woke_display = true;
            } else {
                display.clear();
                let _ = display.flush();
                oled_power_off(&i2c_shared);
            }
            display_is_on = target_display_on;
        }

        // Securing Watchdog & PM Lock:
        // - Hold CPU at max freq (disabling light sleep) while encrypting/pairing.
        // - Delay slave security request so host-initiated encryption isn't raced.
        // - Recover encrypted state if on_authentication_complete was missed, and
        //   disconnect stuck unencrypted peers after AUTH_TIMEOUT.
        let mut is_auth_ready = auth_ready.load(Ordering::Acquire);
        if state == MachineState::Connected && !is_auth_ready {
            let conns: Vec<_> = server.connections().collect();
            if conns.is_empty() {
                println!("Connected state with 0 links; recovering to Idle");
                let mut s = server_arc.lock().unwrap();
                if *s == MachineState::Connected {
                    *s = MachineState::Idle;
                }
            } else if let Some(enc_desc) = conns.iter().find(|d| d.encrypted()) {
                println!(
                    "Recovered encrypted connection: {:?}",
                    enc_desc.id_address()
                );
                auth_ready.store(true, Ordering::Release);
                is_auth_ready = true;
                let _ = server.update_conn_params(enc_desc.conn_handle(), 12, 12, 30, 400);
            } else if let Some(ct) = connect_time {
                let elapsed = now.duration_since(ct);
                if !security_initiated && elapsed >= config::SECURITY_INITIATE_DELAY {
                    security_initiated = true;
                    for desc in &conns {
                        let rc =
                            unsafe { esp_idf_sys::ble_gap_security_initiate(desc.conn_handle()) };
                        if rc != 0 && rc != esp_idf_sys::BLE_HS_EALREADY as i32 {
                            println!("ble_gap_security_initiate failed: rc={}", rc);
                        }
                    }
                } else if !auth_disconnect_sent && elapsed >= config::AUTH_TIMEOUT {
                    auth_disconnect_sent = true;
                    println!(
                        "BLE securing timeout ({:?}); disconnecting unencrypted peer",
                        elapsed
                    );
                    for desc in &conns {
                        let _ = server.disconnect(desc.conn_handle());
                    }
                }
            }
        }

        // Keep CPU at max freq and disable light sleep during the brief securing handshake.
        if let Some(lock) = &mut sec_pm_lock {
            lock.set_held(state == MachineState::Connected && !is_auth_ready);
        }

        // Update Display
        let is_pairing_blink = state == MachineState::Pairing
            && (now.duration_since(blink_timer).as_millis() % 1000 < 500);
        let is_reconnecting = wakeup_key_to_send.is_some();
        let current_display_state = (
            state,
            k1_p,
            k2_p,
            k3_p,
            key2_mode,
            is_pairing_blink || is_reconnecting,
            is_mode_toast,
            is_auth_ready,
        );

        if display_is_on && current_display_state != last_display_state {
            display.clear();

            let header_style = MonoTextStyle::new(&FONT_6X10, BinaryColor::On);
            let status_style = MonoTextStyle::new(&FONT_8X13, BinaryColor::On);

            // App Title
            let _ = Text::with_alignment(
                "RUSTY BALCON",
                Point::new(64, 10),
                header_style,
                Alignment::Center,
            )
            .draw(&mut display);

            // Separator Line
            let _ = Line::new(Point::new(0, 14), Point::new(127, 14))
                .into_styled(PrimitiveStyle::with_stroke(BinaryColor::On, 1))
                .draw(&mut display);

            // Connection Status
            let status_text = if is_mode_toast {
                match key2_mode {
                    Key2Mode::Voice => "MODE: VOICE",
                    Key2Mode::Esc => "MODE: ESC",
                }
            } else {
                match state {
                    MachineState::Idle => {
                        if wakeup_key_to_send.is_some() {
                            "RECONNECTING..."
                        } else {
                            "IDLE"
                        }
                    }
                    MachineState::Pairing => {
                        if is_pairing_blink {
                            ">> PAIRING <<"
                        } else {
                            "-- PAIRING --"
                        }
                    }
                    MachineState::Connected => {
                        if is_auth_ready {
                            "CONNECTED"
                        } else {
                            "SECURING..."
                        }
                    }
                }
            };
            let _ = Text::with_alignment(
                status_text,
                Point::new(64, 33),
                status_style,
                Alignment::Center,
            )
            .draw(&mut display);

            // Key Visualization Boxes
            let key_width = 24u32;
            let key_height = 14u32;
            let key_y = 42i32;
            let key_xs = [14i32, 52, 90];
            let key_labels = ["GLB", key2_mode.label(), "ENT"];
            let key_pressed = [k1_p, k2_p, k3_p];

            for i in 0..3 {
                let x = key_xs[i];
                let pressed = key_pressed[i];
                let rect = Rectangle::new(Point::new(x, key_y), Size::new(key_width, key_height));
                let style = if pressed {
                    PrimitiveStyle::with_fill(BinaryColor::On)
                } else {
                    PrimitiveStyle::with_stroke(BinaryColor::On, 1)
                };
                let _ = rect.into_styled(style).draw(&mut display);

                let text_style = if pressed {
                    MonoTextStyleBuilder::new()
                        .font(&FONT_6X10)
                        .text_color(BinaryColor::Off)
                        .build()
                } else {
                    header_style
                };
                let _ = Text::with_alignment(
                    key_labels[i],
                    Point::new(x + key_width as i32 / 2, key_y + 11),
                    text_style,
                    Alignment::Center,
                )
                .draw(&mut display);
            }

            if let Err(e) = display.flush() {
                println!("Display flush error: {:?}", e);
            }
            if just_woke_display {
                oled_power_on(&i2c_shared);
            }
            last_display_state = current_display_state;
        } else if just_woke_display {
            oled_power_on(&i2c_shared);
        }

        match state {
            MachineState::Connected => {
                // Replay the key that woke us from deep sleep once auth & CCCD subscription are ready.
                if let Some(ct) = connect_time {
                    let elapsed = now.duration_since(ct);
                    if wakeup_key_to_send.is_some() && elapsed >= config::WAKEUP_REPLAY_TIMEOUT {
                        println!("Dropping stale wakeup key (auth/subscribe timeout)");
                        wakeup_key_to_send = None;
                    } else if is_auth_ready
                        && elapsed >= config::WAKEUP_REPLAY_AUTH_DELAY
                        && let Some((k1_wake, k2_wake, k3_wake)) = wakeup_key_to_send
                    {
                        let esc_wake = k2_wake && key2_mode == Key2Mode::Esc;
                        let voice_wake = k2_wake && key2_mode == Key2Mode::Voice;
                        let need_kb = k3_wake || esc_wake;
                        let need_cons = k1_wake || voice_wake;

                        let kb_ready = !need_kb || keyboard_report.lock().subscribed_count() > 0;
                        let cons_ready =
                            !need_cons || consumer_report.lock().subscribed_count() > 0;

                        if kb_ready && cons_ready {
                            wakeup_key_to_send = None;
                            println!(
                                "Replaying wakeup key: k1={} k2={} k3={}",
                                k1_wake, k2_wake, k3_wake
                            );

                            if need_kb {
                                keyboard_report
                                    .lock()
                                    .set_value(&hid::create_keyboard_report(k3_wake, esc_wake))
                                    .notify();
                                FreeRtos::delay_ms(50);
                                keyboard_report
                                    .lock()
                                    .set_value(&hid::create_keyboard_report(false, false))
                                    .notify();
                                last_kb_report = [0u8; 8];
                            }
                            if need_cons {
                                consumer_report
                                    .lock()
                                    .set_value(&hid::create_consumer_report(k1_wake, voice_wake))
                                    .notify();
                                FreeRtos::delay_ms(50);
                                consumer_report
                                    .lock()
                                    .set_value(&hid::create_consumer_report(false, false))
                                    .notify();
                                last_cons_report = [0u8; 1];
                            }
                        }
                    }
                }

                // Filter out keys if user is holding them for mode toggle
                if is_auth_ready {
                    let send_k1 = k1_p && !mode_hold_triggered;
                    let send_k2 = k2_p && !mode_hold_triggered;
                    let send_k3 = k3_p;

                    let esc_pressed = send_k2 && key2_mode == Key2Mode::Esc;
                    let voice_pressed = send_k2 && key2_mode == Key2Mode::Voice;

                    let current_kb = hid::create_keyboard_report(send_k3, esc_pressed);
                    if current_kb != last_kb_report {
                        keyboard_report.lock().set_value(&current_kb).notify();
                        last_kb_report = current_kb;
                    }

                    let current_cons = hid::create_consumer_report(send_k1, voice_pressed);
                    if current_cons != last_cons_report {
                        consumer_report.lock().set_value(&current_cons).notify();
                        last_cons_report = current_cons;
                    }
                }
            }
            MachineState::Idle => {}
            MachineState::Pairing => {}
        }

        // Sleep / Wait Strategy:
        // - Active keypress or LED flash -> 10ms poll for debounce & hold timing
        // - Pairing heartbeat -> 20ms poll for smooth 50 Hz LED animation
        // - Truly idle -> block on FreeRTOS task notification so tickless idle
        //   automatically enters light sleep until a key interrupt or next timer deadline
        if any_key || key_flash_until.is_some() {
            FreeRtos::delay_ms(10);
        } else if state == MachineState::Pairing {
            FreeRtos::delay_ms(20);
        } else {
            let mut next_deadline: Option<Duration> = None;
            let mut push_deadline = |d: Duration| {
                next_deadline = Some(match next_deadline {
                    Some(cur) => cur.min(d),
                    None => d,
                });
            };

            if let Some(until) = mode_toast_until {
                push_deadline(until.saturating_duration_since(now));
            }
            if display_is_on {
                push_deadline(
                    config::DISPLAY_TIMEOUT.saturating_sub(now.duration_since(last_activity)),
                );
            }
            if state == MachineState::Idle {
                if fast_advertising && wakeup_key_to_send.is_none() {
                    push_deadline(
                        config::FAST_ADV_DURATION.saturating_sub(now.duration_since(idle_since)),
                    );
                }
                push_deadline(
                    config::INACTIVITY_TIMEOUT.saturating_sub(now.duration_since(last_activity)),
                );
            }
            if state == MachineState::Connected
                && let Some(ct) = connect_time
            {
                let elapsed = now.duration_since(ct);
                if !is_auth_ready {
                    if !security_initiated {
                        push_deadline(config::SECURITY_INITIATE_DELAY.saturating_sub(elapsed));
                    } else if !auth_disconnect_sent {
                        push_deadline(config::AUTH_TIMEOUT.saturating_sub(elapsed));
                    }
                }
                if wakeup_key_to_send.is_some() {
                    if is_auth_ready && elapsed < config::WAKEUP_REPLAY_AUTH_DELAY {
                        push_deadline(config::WAKEUP_REPLAY_AUTH_DELAY.saturating_sub(elapsed));
                    } else {
                        push_deadline(config::WAKEUP_REPLAY_TIMEOUT.saturating_sub(elapsed));
                    }
                }
            }

            unsafe {
                for pin in [config::KEY1_GPIO, config::KEY2_GPIO, config::KEY3_GPIO] {
                    esp_idf_sys::gpio_wakeup_enable(
                        pin as _,
                        esp_idf_sys::gpio_int_type_t_GPIO_INTR_LOW_LEVEL,
                    );
                }
            }
            let _ = key1.enable_interrupt();
            let _ = key2.enable_interrupt();
            let _ = key3.enable_interrupt();

            // Re-check after arming interrupts to close TOCTOU window
            let still_idle = !key1.is_low()
                && !key2.is_low()
                && !key3.is_low()
                && *server_arc.lock().unwrap() == state
                && auth_ready.load(Ordering::Acquire) == is_auth_ready
                && conn_gen.load(Ordering::Acquire) == last_conn_gen
                && disc_gen.load(Ordering::Acquire) == last_disc_gen;
            if still_idle {
                let wait_ticks = next_deadline
                    .map(|d| TickType::from(d).ticks().max(1))
                    .unwrap_or(BLOCK);
                let _ = notification.wait(wait_ticks);
            }

            let _ = key1.disable_interrupt();
            let _ = key2.disable_interrupt();
            let _ = key3.disable_interrupt();
            unsafe {
                for pin in [config::KEY1_GPIO, config::KEY2_GPIO, config::KEY3_GPIO] {
                    esp_idf_sys::gpio_wakeup_disable(pin as _);
                }
            }
        }
    }
}
