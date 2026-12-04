use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::TryRecvError;
use std::sync::mpsc::{
    self,
};
use std::time::Duration;
use std::time::Instant;

const QUEUED_FRAMES: usize = 4;

pub struct BackgroundFrame {
    pub pixels: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Time to show this frame. A static image has no delay.
    pub delay: Option<Duration>,
}

/// Decode on a worker and keep at most four frames queued. Dropping the
/// receiver releases a blocked producer and stops playback.
pub struct BackgroundPlayback {
    frames: Receiver<BackgroundFrame>,
    next_frame: Option<Instant>,
}

impl BackgroundPlayback {
    pub fn open(path: PathBuf) -> std::io::Result<Self> {
        let frames = decode_background(path)?;
        Ok(Self {
            frames,
            next_frame: Some(Instant::now()),
        })
    }

    /// Wait for the first frame during GPU preparation.
    pub fn first_frame(&mut self) -> Option<BackgroundFrame> {
        let frame = self.frames.recv().ok()?;
        self.next_frame = frame.delay.map(|delay| Instant::now() + delay);
        Some(frame)
    }

    /// Return the latest frame due for display without blocking.
    pub fn advance(&mut self) -> Option<BackgroundFrame> {
        self.advance_at(Instant::now())
    }

    fn advance_at(
        &mut self,
        now: Instant,
    ) -> Option<BackgroundFrame> {
        let mut latest = None;
        for _ in 0..QUEUED_FRAMES {
            let Some(deadline) = self.next_frame.filter(|&deadline| deadline <= now) else {
                break;
            };
            match self.frames.try_recv() {
                Ok(frame) => {
                    self.next_frame = frame.delay.map(|delay| deadline + delay);
                    latest = Some(frame);
                }
                Err(TryRecvError::Empty) => {
                    self.next_frame = Some(now + Duration::from_millis(16));
                    break;
                }
                Err(TryRecvError::Disconnected) => {
                    self.next_frame = None;
                    break;
                }
            }
        }
        // A long pause should not make one redraw consume an entire video.
        if self.next_frame.is_some_and(|deadline| deadline <= now) {
            self.next_frame = latest
                .as_ref()
                .and_then(|frame| frame.delay)
                .map(|delay| now + delay);
        }
        latest
    }

    pub fn next_frame_in(&self) -> Option<Duration> {
        self.next_frame
            .map(|at| at.saturating_duration_since(Instant::now()))
    }
}

fn decode_background(path: PathBuf) -> std::io::Result<Receiver<BackgroundFrame>> {
    let (tx, rx) = mpsc::sync_channel(QUEUED_FRAMES);
    std::thread::Builder::new()
        .name("bg-decoder".into())
        .spawn(move || {
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    log::warn!("background image: cannot read {}: {error}", path.display());
                    return;
                }
            };

            #[cfg(feature = "oxideav")]
            if is_animated_format(&bytes) {
                let Some(mut reader) = crate::oxideav_decoder::FrameReader::open(bytes) else {
                    return;
                };
                let (width, height) = (reader.width, reader.height);
                while let Some((pixels, delay)) = reader.next_frame_looping() {
                    let delay = Some(delay.max(Duration::from_millis(1)));
                    if tx
                        .send(BackgroundFrame {
                            pixels,
                            width,
                            height,
                            delay,
                        })
                        .is_err()
                    {
                        return;
                    }
                }
                log::warn!(
                    "background image: could not continue decoding {}",
                    path.display()
                );
                return;
            }

            let Some(image) = crate::decode_image(&bytes) else {
                log::warn!("background image: could not decode {}", path.display());
                return;
            };
            if let Some(frame) = image.frames.first() {
                let _ = tx.send(BackgroundFrame {
                    pixels: frame.pixels.clone(),
                    width: image.width,
                    height: image.height,
                    delay: None,
                });
            }
        })?;
    Ok(rx)
}

#[cfg(any(feature = "oxideav", test))]
fn is_animated_format(bytes: &[u8]) -> bool {
    infer::get(bytes).is_some_and(|kind| {
        matches!(
            kind.mime_type(),
            "image/gif"
                | "video/mp4"
                | "video/webm"
                | "video/x-matroska"
                | "video/quicktime"
                | "video/x-msvideo"
        )
    })
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;
    use std::time::Instant;

    use super::BackgroundFrame;
    use super::BackgroundPlayback;
    use super::is_animated_format;

    #[test]
    fn animated_background_waits_for_frame_deadlines_and_stops_at_disconnect() {
        let (tx, frames) = mpsc::sync_channel(2);
        let start = Instant::now();
        let period = Duration::from_millis(40);
        for pixel in [120, 240] {
            tx.send(BackgroundFrame {
                pixels: vec![pixel, 0, 0, 255],
                width: 1,
                height: 1,
                delay: Some(period),
            })
            .unwrap();
        }
        drop(tx);
        let mut playback = BackgroundPlayback {
            frames,
            next_frame: Some(start),
        };
        assert_eq!(playback.advance_at(start).unwrap().pixels[0], 120);
        assert!(playback.advance_at(start + period / 2).is_none());
        assert_eq!(playback.advance_at(start + period).unwrap().pixels[0], 240);
        assert!(playback.advance_at(start + period * 2).is_none());
        assert!(playback.next_frame_in().is_none());
    }

    #[test]
    fn sniffs_gif_as_animated() {
        // GIF magic: "GIF89a" / "GIF87a".
        assert!(is_animated_format(b"GIF89a\x00\x00"));
        assert!(is_animated_format(b"GIF87a\x00\x00"));
    }

    #[test]
    fn sniffs_video_as_animated() {
        // Minimal ftyp box header for MP4/MOV.
        let mut ftyp = vec![0u8; 12];
        ftyp[3] = 12; // box size
        ftyp[4..8].copy_from_slice(b"ftyp");
        ftyp[8..12].copy_from_slice(b"isom");
        assert!(is_animated_format(&ftyp));

        // infer needs the EBML document type and enough bytes to sniff the
        // header.
        for header in [
            b"\x1A\x45\xDF\xA3\x87\x42\x82\x84webm".as_slice(),
            b"\x1A\x45\xDF\xA3\x8B\x42\x82\x88matroska".as_slice(),
        ] {
            let mut ebml = header.to_vec();
            ebml.resize(512, 0);
            assert!(is_animated_format(&ebml));
        }
    }

    #[test]
    fn png_not_treated_as_animated() {
        let png_magic = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0];
        assert!(!is_animated_format(&png_magic));
    }
}
