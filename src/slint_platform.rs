//! Slint platform setup for the board's software-rendered player.
use crate::{
    slint_ui::PlayerScreen,
    waveshare_5dsi_touch_a::{HEIGHT, WIDTH},
};
use alloc::{boxed::Box, rc::Rc};
use core::time::Duration;
use slint::{
    ComponentHandle, LogicalPosition, PhysicalSize,
    platform::{
        Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
        software_renderer::{
            MinimalSoftwareWindow, RenderingRotation, RepaintBufferType, Rgb565Pixel,
        },
    },
};

struct DisplayPlatform(Rc<MinimalSoftwareWindow>);

impl Platform for DisplayPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }

    fn duration_since_start(&self) -> Duration {
        Duration::from_micros(
            esp_hal::time::Instant::now()
                .duration_since_epoch()
                .as_micros(),
        )
    }
}

/// Board-specific window, input translation and framebuffer rendering.
pub struct Display {
    window: Rc<MinimalSoftwareWindow>,
    touch: Option<LogicalPosition>,
}

impl Display {
    pub fn initialize() -> Result<(Self, PlayerScreen), PlatformError> {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::SwappedBuffers);
        slint::platform::set_platform(Box::new(DisplayPlatform(window.clone())))
            .map_err(|_| PlatformError::Other("Slint platform already initialized".into()))?;
        let screen = PlayerScreen::new()?;
        window.set_size(PhysicalSize::new(HEIGHT as u32, WIDTH as u32));
        screen.show()?;
        Ok((
            Self {
                window,
                touch: None,
            },
            screen,
        ))
    }

    pub fn touch(&mut self, sample: crate::gt911::Sample) {
        use crate::gt911::Sample;
        let button = PointerEventButton::Left;
        let event = match sample {
            Sample::Unchanged => return,
            Sample::Released => {
                let Some(position) = self.touch.take() else {
                    return;
                };
                self.window
                    .dispatch_event(WindowEvent::PointerReleased { position, button });
                WindowEvent::PointerExited
            }
            Sample::Pressed { x, y } => {
                let x = x.min(WIDTH as u16 - 1);
                let y = y.min(HEIGHT as u16 - 1);
                // Invert the renderer's clockwise rotation for native touch coordinates.
                let position = LogicalPosition::new(y.into(), (WIDTH as u16 - 1 - x).into());
                match self.touch.replace(position) {
                    None => WindowEvent::PointerPressed { position, button },
                    Some(previous) if previous == position => return,
                    Some(_) => WindowEvent::PointerMoved { position },
                }
            }
        };
        self.window.dispatch_event(event);
    }

    pub fn request_redraw(&self) {
        WindowAdapter::request_redraw(self.window.as_ref());
    }

    pub fn draw(
        &mut self,
        framebuffer: &mut [u8],
        overlay: impl FnOnce(&mut [Rgb565Pixel]),
    ) -> bool {
        slint::platform::update_timers_and_animations();
        // The scanout buffers are aligned and use the same RGB565 layout as Slint.
        let pixels = unsafe {
            core::slice::from_raw_parts_mut(
                framebuffer.as_mut_ptr().cast::<Rgb565Pixel>(),
                WIDTH * HEIGHT,
            )
        };
        self.window.draw_if_needed(|renderer| {
            renderer.set_rendering_rotation(RenderingRotation::Rotate90);
            renderer.render(pixels, WIDTH);
            overlay(pixels);
        })
    }
}
