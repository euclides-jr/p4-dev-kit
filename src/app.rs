//! Player screen and touchscreen integration.
use crate::{gt911, perf, slint_platform::Display, slint_ui::Ui};

pub struct App {
    ui: Ui,
    display: Display,
    frames: u32,
    performance: perf::Sampler,
}

impl App {
    pub fn new() -> Result<Self, slint::platform::PlatformError> {
        let (display, screen) = Display::initialize()?;
        Ok(Self {
            ui: Ui::new(screen),
            display,
            frames: 0,
            performance: perf::Sampler::new(0),
        })
    }

    pub fn update(&mut self) {
        for _ in 0..gt911::EVENTS.capacity() {
            let Ok(sample) = gt911::EVENTS.try_receive() else {
                break;
            };
            self.display.touch(sample);
        }
        self.ui.update();
        self.performance.report(self.frames);
    }

    pub fn draw(&mut self, framebuffer: &mut [u8]) -> bool {
        if self.ui.take_camera_redraw() {
            self.display.request_redraw();
        }
        self.display
            .draw(framebuffer, |pixels| self.ui.draw_camera(pixels))
    }

    /// True while the Camera tab shows live video.
    pub fn camera_streaming(&self) -> bool {
        self.ui.camera_streaming()
    }

    pub fn presented(&mut self) {
        self.frames = self.frames.wrapping_add(1);
    }
}
