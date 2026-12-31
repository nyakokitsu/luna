#[path = "hardware.rs"]
mod hardware;

use luna::{LedTopology, StationSpec};

// Some Street revisions have only a logo and a separate charge indicator.
// The red charge LEDs are not a four-pixel RGB ring.
const LOGO: &[&str] = &["led.logo", "led.logo.rgb", "led.logo.3", "led.pattern.v1"];
const RING_AND_LOGO: &[&str] = &[
    "led.ring.rgb",
    "led.ring.4",
    "led.logo",
    "led.logo.rgb",
    "led.logo.3",
    "led.pattern.v1",
];

pub fn spec() -> StationSpec {
    spec_for(hardware::has_ring(std::path::Path::new(hardware::LED_ROOT)))
}

fn spec_for(has_ring: bool) -> StationSpec {
    let ring_count = if has_ring { hardware::RING_COUNT } else { 0 };
    StationSpec {
        model: "mango",
        led_profile: "mango",
        led_count: if has_ring {
            ring_count
        } else {
            hardware::LOGO_COUNT
        },
        led_topology: LedTopology {
            ring_count,
            has_logo: true,
            logo_count: hardware::LOGO_COUNT,
        },
        color_order: luna::ColorOrder::Rgb,
        led_calibration: None,
        create_led_backend: if has_ring {
            hardware::create_led_backend::<true>
        } else {
            hardware::create_led_backend::<false>
        },
        create_microphone_backend: || None,
        create_clock_backend: || None,
        capabilities: if has_ring { RING_AND_LOGO } else { LOGO },
        input_actions: &[],
        input_gestures: &[],
        gpio_inputs: &[],
    }
}
