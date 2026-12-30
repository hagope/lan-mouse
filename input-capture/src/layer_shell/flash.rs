//! Four click-through strips keep the cost proportional to the screen perimeter.
use super::{
    Anchor, Connection, Dispatch, KeyboardInteractivity, Layer, Position, QueueHandle, State,
    WlSurface, ZwlrLayerSurfaceV1, wl_shm, zwlr_layer_surface_v1,
};
use std::{io::Write, os::fd::AsFd, pin::Pin, time::Duration};
use tokio::time::{Sleep, sleep};

const DURATION: Duration = Duration::from_millis(480);
// Premultiplied ARGB, from the outer edge inward. A dark inside edge
// keeps the cyan visible even over a white window.
const COLORS: [u32; 12] = [
    0xff00d6ff, 0xff00eeff, 0xff00eeff, 0xffdfffff, 0xffdfffff, 0xff00eeff, 0xff00eeff, 0xff00d6ff,
    0xff009cce, 0xe000375a, 0x80002a40, 0x40001420,
];
const WIDTH: u32 = COLORS.len() as u32;

pub(super) struct Flash {
    sides: [Side; 4],
    pub(super) expiry: Pin<Box<Sleep>>,
}

struct Side {
    surface: WlSurface,
    layer: ZwlrLayerSurfaceV1,
}

impl Drop for Side {
    fn drop(&mut self) {
        self.layer.destroy();
        self.surface.destroy();
    }
}

impl Flash {
    pub(super) fn new(state: &State) -> Self {
        let qh = &state.qh;
        let globals = &state.globals;
        let empty = globals.compositor.create_region(qh, ());
        let sides = [
            Position::Top,
            Position::Bottom,
            Position::Left,
            Position::Right,
        ]
        .map(|edge| {
            let surface = globals.compositor.create_surface(qh, ());
            surface.set_input_region(Some(&empty));
            // Let the compositor pick its active output, independent of the
            // peer's screen size and the desktop's scaling factor.
            let layer = globals.layer_shell.get_layer_surface(
                &surface,
                None,
                Layer::Overlay,
                "lan-mouse-entry".into(),
                qh,
                edge,
            );
            let (anchor, width, height) = match edge {
                Position::Top => (Anchor::Top | Anchor::Left | Anchor::Right, 0, WIDTH),
                Position::Bottom => (Anchor::Bottom | Anchor::Left | Anchor::Right, 0, WIDTH),
                Position::Left => (Anchor::Left | Anchor::Top | Anchor::Bottom, WIDTH, 0),
                Position::Right => (Anchor::Right | Anchor::Top | Anchor::Bottom, WIDTH, 0),
            };
            layer.set_anchor(anchor);
            layer.set_size(width, height);
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            surface.commit();
            Side { surface, layer }
        });
        empty.destroy();
        Self {
            sides,
            expiry: Box::pin(sleep(DURATION)),
        }
    }
}

fn pixels(edge: Position, width: u32, height: u32) -> Vec<u8> {
    let mut bytes = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let distance = match edge {
                Position::Top => y,
                Position::Bottom => height - 1 - y,
                Position::Left => x,
                Position::Right => width - 1 - x,
            };
            bytes.extend_from_slice(&COLORS[distance as usize].to_ne_bytes());
        }
    }
    bytes
}

impl Dispatch<ZwlrLayerSurfaceV1, Position> for State {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        edge: &Position,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        // A configure can still be queued when a quick crossing ends the flash.
        let Some(side) = state
            .flash
            .as_ref()
            .and_then(|f| f.sides.iter().find(|s| &s.layer == layer))
        else {
            return;
        };
        let zwlr_layer_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = event
        else {
            return;
        };
        layer.ack_configure(serial);
        let (w, h) = match edge {
            Position::Top | Position::Bottom => (width, WIDTH),
            Position::Left | Position::Right => (WIDTH, height),
        };
        if w == 0 || h == 0 || w.max(h) > 65536 {
            return;
        }

        let data = pixels(*edge, w, h);
        let file = tempfile::tempfile().and_then(|mut file| {
            file.write_all(&data)?;
            Ok(file)
        });
        let file = match file {
            Ok(file) => file,
            Err(e) => {
                log::warn!("cannot draw entry border: {e}");
                return;
            }
        };
        let pool = state
            .globals
            .shm
            .create_pool(file.as_fd(), data.len() as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            w as i32,
            h as i32,
            (w * 4) as i32,
            wl_shm::Format::Argb8888,
            qh,
            (),
        );
        pool.destroy();
        side.surface.attach(Some(&buffer), 0, 0);
        side.surface.damage(0, 0, w as i32, h as i32);
        side.surface.commit();
        buffer.destroy();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "displays a border on the active Wayland desktop"]
    async fn flash_expires_while_idle() {
        use super::super::LayerShellInputCapture;
        use crate::Capture;
        use futures::StreamExt;
        use tokio::time::timeout;

        let mut capture = LayerShellInputCapture::new().unwrap();
        capture.set_entry_flash(true);
        assert!(timeout(DURATION / 2, capture.next()).await.is_err());
        assert!(capture.0.get_ref().state.flash.is_some());
        // A retry of Enter should not extend the original timer.
        capture.set_entry_flash(true);
        assert!(timeout(DURATION * 3 / 4, capture.next()).await.is_err());
        assert!(capture.0.get_ref().state.flash.is_none());
    }

    #[test]
    fn all_four_edges_shade_towards_the_center() {
        let forward: Vec<u8> = COLORS.into_iter().flat_map(u32::to_ne_bytes).collect();
        let reverse: Vec<u8> = COLORS
            .into_iter()
            .rev()
            .flat_map(u32::to_ne_bytes)
            .collect();
        assert_eq!(pixels(Position::Left, WIDTH, 1), forward);
        assert_eq!(pixels(Position::Top, 1, WIDTH), forward);
        assert_eq!(pixels(Position::Right, WIDTH, 1), reverse);
        assert_eq!(pixels(Position::Bottom, 1, WIDTH), reverse);
    }
}
