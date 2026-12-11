//! Cached PNG placements for applications showing still images.

use std::io::{self, Cursor, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use image::{DynamicImage, ImageFormat};

use crate::kitty::{self, PngPlacement};

static NEXT_IMAGE: AtomicU32 = AtomicU32::new(1);
static OUTPUT: Mutex<Vec<u8>> = Mutex::new(Vec::new());

/// A still image with a reusable placement. Applications own their source
/// images so they can also use them with other graphics protocols.
#[derive(Default)]
pub struct Raster {
    placement: Option<PngPlacement>,
    generation: u64,
}

impl Raster {
    /// Paint placeholders via `paint` and queue the required image commands.
    /// Keep the cell aspect ratio stable across compatible tmux clients.
    pub fn render(
        &mut self,
        image: &DynamicImage,
        area: (u16, u16),
        cell: (u16, u16),
        generation: u64,
        mut paint: impl FnMut(u16, u16, &str, (u8, u8, u8)),
    ) {
        let Some((cols, rows)) = kitty::fit((image.width(), image.height()), area, cell) else {
            return;
        };
        if self.placement.is_none() {
            let mut png = Cursor::new(Vec::new());
            if image.write_to(&mut png, ImageFormat::Png).is_err() {
                return;
            }
            let id = loop {
                let id = NEXT_IMAGE.fetch_add(1, Ordering::Relaxed) & 0x00ff_ffff;
                if id != 0 {
                    break id;
                }
            };
            self.placement = Some(PngPlacement::new(id, png.into_inner()));
        }
        let placement = self.placement.as_mut().expect("placement was initialized");
        placement.render(
            &mut OUTPUT.lock().unwrap_or_else(|err| err.into_inner()),
            cols,
            rows,
            self.generation != generation,
            in_tmux(),
        );
        self.generation = generation;
        let color = placement.foreground();
        for row in 0..rows {
            for col in 0..cols {
                let glyph = kitty::placeholder(row, col).expect("bounded cell");
                paint(col, row, &glyph, color);
            }
        }
    }

    /// Queue removal of this placement from the terminal.
    pub fn clear(&mut self) {
        if let Some(mut placement) = self.placement.take() {
            placement.remove(
                &mut OUTPUT.lock().unwrap_or_else(|err| err.into_inner()),
                in_tmux(),
            );
        }
    }
}

impl Drop for Raster {
    fn drop(&mut self) {
        self.clear();
    }
}

fn in_tmux() -> bool {
    std::env::var_os("TMUX").is_some()
}

/// Write queued graphics commands after painting the current TUI frame.
pub fn flush(out: &mut impl Write) -> io::Result<()> {
    let output = std::mem::take(&mut *OUTPUT.lock().unwrap_or_else(|err| err.into_inner()));
    if !output.is_empty() {
        out.write_all(&output)?;
        out.flush()?;
    }
    Ok(())
}
