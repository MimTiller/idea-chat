//! Stream callbacks on the app's thread.
//!
//! `AudioStream::subscribe` runs its callback on whichever thread writes the stream: the main thread on the web, but natively
//! the producer's thread (the neural stage's worker, an audio callback), and so it demands `Send`. The sender's state (the
//! packer, the clocks, the stats) is `Rc` and lives on the app's thread. Natively each frame is copied onto a channel and a task
//! on the app's executor runs the callback there; on the web it is a direct subscription, as before.

use media_stream::{AudioFrame, AudioStream, AudioSubscription};

/// A subscription made with [`subscribe`]; dropping it stops the callback.
pub(crate) struct LocalSubscription {
    _subscription: AudioSubscription,
    #[cfg(not(target_arch = "wasm32"))]
    alive: std::rc::Rc<std::cell::Cell<bool>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for LocalSubscription {
    fn drop(&mut self) {
        self.alive.set(false);
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn subscribe(stream: &AudioStream, callback: impl FnMut(&AudioFrame) + 'static) -> LocalSubscription {
    LocalSubscription { _subscription: stream.subscribe(callback) }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn subscribe(stream: &AudioStream, mut callback: impl FnMut(&AudioFrame) + 'static) -> LocalSubscription {
    use futures::StreamExt;
    let (tx, mut rx) = futures::channel::mpsc::unbounded::<(Vec<f32>, u32, u16, u64)>();
    let subscription = stream.subscribe(move |f: &AudioFrame| {
        let _ = tx.unbounded_send((f.samples.to_vec(), f.sample_rate, f.channels, f.pts_micros));
    });
    let alive = std::rc::Rc::new(std::cell::Cell::new(true));
    let running = alive.clone();
    runtime_core::driver::spawn_detached(async move {
        while let Some((samples, sample_rate, channels, pts_micros)) = rx.next().await {
            if !running.get() {
                break;
            }
            callback(&AudioFrame { samples: &samples, sample_rate, channels, pts_micros });
        }
    });
    LocalSubscription { _subscription: subscription, alive }
}
