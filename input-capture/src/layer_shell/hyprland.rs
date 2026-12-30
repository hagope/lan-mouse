//! A click-through Wayland surface receives no pointer motion. Read Hyprland's
//! logical cursor position asynchronously, without spawning hyprctl or grabbing input.
use super::OutputInfo;
use futures::stream::{self, BoxStream};
use std::{
    env,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    time::{sleep, timeout},
};

pub(super) type Positions = BoxStream<'static, Option<(i32, i32)>>;

pub(super) fn positions() -> Option<Positions> {
    let path = PathBuf::from(env::var_os("XDG_RUNTIME_DIR")?)
        .join("hypr")
        .join(env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?)
        .join(".socket.sock");
    Some(Box::pin(stream::unfold(
        (path, Duration::ZERO),
        |(path, delay)| async move {
            sleep(delay).await;
            let pos = timeout(Duration::from_millis(150), cursor(&path))
                .await
                .ok()
                .flatten();
            // Back off on missing IPC, leaving the normal entry flash available.
            let delay = if pos.is_some() {
                Duration::from_millis(50)
            } else {
                Duration::from_secs(2)
            };
            Some((pos, (path, delay)))
        },
    )))
}

async fn cursor(path: &Path) -> Option<(i32, i32)> {
    let mut socket = UnixStream::connect(path).await.ok()?;
    socket.write_all(b"/cursorpos").await.ok()?;
    let mut reply = String::new();
    socket.take(64).read_to_string(&mut reply).await.ok()?;
    let (x, y) = reply.split_once(',')?;
    Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
}

pub(super) fn near_edge(info: &OutputInfo, (x, y): (i32, i32), px: u32) -> bool {
    let (w, h) = info.size;
    let x = x.saturating_sub(info.position.0);
    let y = y.saturating_sub(info.position.1);
    (0..w).contains(&x)
        && (0..h).contains(&y)
        && (x.min(w - 1 - x).min(y).min(h - 1 - y) as u32) < px
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_zone_uses_output_local_logical_pixels() {
        let info = OutputInfo {
            position: (-100, 10),
            size: (100, 80),
            ..Default::default()
        };
        for pos in [
            (-100, 50),
            (-91, 50),
            (-10, 50),
            (-1, 50),
            (-50, 19),
            (-50, 80),
        ] {
            assert!(near_edge(&info, pos, 10), "{pos:?}");
            assert!(!near_edge(&info, pos, 0));
        }
        for pos in [
            (-90, 50),
            (-11, 50),
            (-50, 20),
            (-50, 79),
            (0, 50),
            (-101, 10),
            (-50, 90),
        ] {
            assert!(!near_edge(&info, pos, 10), "{pos:?}");
        }
    }
}
