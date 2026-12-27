//! Bounded latest-frame stream channel.
//!
//! Uses a `tokio::sync::watch` slot so producers never block and consumers
//! always observe only the newest frame instead of a growing backlog.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, TryLockError};

use tokio::sync::watch;

use crate::error::CaptureError;
use crate::pipeline::{EncodeOptions, EncodedFrame, FrameProcessor, RawFrame};
use crate::types::CapturedFrame;

/// Factory for a bounded latest-frame channel.
pub struct LatestFrameChannel;

impl LatestFrameChannel {
    /// Create a `(LatestFrameSender, LatestFrameReceiver)` pair.
    #[allow(clippy::new_ret_no_self)]
    pub fn new() -> (LatestFrameSender, LatestFrameReceiver) {
        let (tx, rx) = watch::channel::<Option<(u64, u64, Arc<CapturedFrame>)>>(None);
        let published = Arc::new(AtomicU64::new(0));
        let dropped = Arc::new(AtomicU64::new(0));
        let consumed_seq = Arc::new(AtomicU64::new(0));

        let sender = LatestFrameSender {
            tx,
            published,
            dropped,
            consumed_seq: Arc::clone(&consumed_seq),
        };
        let receiver = LatestFrameReceiver {
            rx,
            consumed_seq: Arc::clone(&consumed_seq),
            last_seen_seq: 0,
        };
        (sender, receiver)
    }
}

/// Non-blocking publisher for the newest captured frame.
#[derive(Clone)]
pub struct LatestFrameSender {
    tx: watch::Sender<Option<(u64, u64, Arc<CapturedFrame>)>>,
    published: Arc<AtomicU64>,
    dropped: Arc<AtomicU64>,
    consumed_seq: Arc<AtomicU64>,
}

impl LatestFrameSender {
    /// Publish a frame, overwriting any unconsumed previous frame.
    ///
    /// Never blocks. If the previously published frame had not been consumed
    /// by [`LatestFrameReceiver::recv_latest`], it is counted as dropped.
    pub fn publish(&self, frame: CapturedFrame) -> u64 {
        self.publish_with_tag(frame, 0)
    }

    /// Publish a frame carrying an action-generation tag. Receivers waiting
    /// for a given minimum tag can discard pre-action stale frames.
    pub fn publish_with_tag(&self, frame: CapturedFrame, tag: u64) -> u64 {
        let old_seq = self.published.fetch_add(1, Ordering::SeqCst);
        if old_seq > 0 && old_seq > self.consumed_seq.load(Ordering::SeqCst) {
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
        let new_seq = old_seq + 1;
        self.tx.send_replace(Some((new_seq, tag, Arc::new(frame))));
        new_seq
    }

    /// Total number of frames passed to [`publish`](Self::publish).
    pub fn published_frames(&self) -> u64 {
        self.published.load(Ordering::SeqCst)
    }

    /// Number of frames superseded before a consumer read them.
    pub fn dropped_frames(&self) -> u64 {
        self.dropped.load(Ordering::SeqCst)
    }
}

/// Receiver that always observes only the latest published frame.
pub struct LatestFrameReceiver {
    rx: watch::Receiver<Option<(u64, u64, Arc<CapturedFrame>)>>,
    consumed_seq: Arc<AtomicU64>,
    last_seen_seq: u64,
}

impl LatestFrameReceiver {
    /// Wait for and return the next unconsumed latest frame.
    ///
    /// Returns `None` only when all senders are dropped and no unconsumed
    /// frame is available. Intermediate frames superseded while waiting are
    /// skipped. An already-consumed sequence is never returned again.
    pub async fn recv_latest(&mut self) -> Option<Arc<CapturedFrame>> {
        self.recv_latest_with_tag().await.map(|(frame, _)| frame)
    }

    async fn recv_next_tagged(&mut self) -> Option<(Arc<CapturedFrame>, u64)> {
        loop {
            {
                let current = self.rx.borrow_and_update();
                if let Some((seq, tag, frame)) = current.as_ref() {
                    if *seq > self.last_seen_seq {
                        self.last_seen_seq = *seq;
                        self.consumed_seq.fetch_max(*seq, Ordering::SeqCst);
                        return Some((Arc::clone(frame), *tag));
                    }
                }
            }
            if self.rx.changed().await.is_err() {
                return None;
            }
        }
    }

    /// Wait for the next unconsumed frame and return it with its tag.
    pub async fn recv_latest_with_tag(&mut self) -> Option<(Arc<CapturedFrame>, u64)> {
        self.recv_next_tagged().await
    }

    /// Wait for the next unconsumed frame whose tag is at least `min_tag`.
    ///
    /// Older frames are consumed/dropped (updating sequence bookkeeping)
    /// until a fresh tagged frame arrives or the channel closes.
    pub async fn recv_latest_for_min_tag(
        &mut self,
        min_tag: u64,
    ) -> Option<(Arc<CapturedFrame>, u64)> {
        loop {
            let (frame, tag) = self.recv_next_tagged().await?;
            if tag >= min_tag {
                return Some((frame, tag));
            }
        }
    }
}

/// Bounded latest high-resolution raw frame cache for on-demand L2 encoding.
///
/// Updates use `try_lock()` only so the capture callback hot path never blocks;
/// encoding clones the `Arc<RawFrame>` and releases the lock before resizing or
/// JPEG encoding.
#[derive(Clone, Default)]
pub struct HighResFrameCache {
    inner: Arc<Mutex<Option<Arc<RawFrame>>>>,
}

impl HighResFrameCache {
    /// Store a new latest raw frame without blocking; returns false if the lock
    /// is currently busy (or poisoned) and the frame was skipped.
    pub fn try_update(&self, frame: RawFrame) -> bool {
        match self.inner.try_lock() {
            Ok(mut slot) => {
                *slot = Some(Arc::new(frame));
                true
            }
            Err(TryLockError::WouldBlock) | Err(TryLockError::Poisoned(_)) => false,
        }
    }

    /// Clear the cached raw frame (for example when a privacy window is
    /// detected so stale pixels can never leak into later L2 grounding).
    pub fn clear(&self) {
        if let Ok(mut slot) = self.inner.lock() {
            *slot = None;
        }
    }

    /// Clone the latest cached raw frame, if any.
    pub fn latest(&self) -> Option<Arc<RawFrame>> {
        self.inner.lock().ok().and_then(|slot| slot.clone())
    }

    /// Clone the latest cached full-resolution raw frame (lock released immediately).
    pub fn latest_frame(&self) -> Option<Arc<RawFrame>> {
        let slot = self.inner.lock().ok()?;
        slot.as_ref().map(Arc::clone)
    }

    /// Encode the latest cached raw frame on demand with the given options.
    ///
    /// Returns `Ok(None)` when the cache is empty. The lock is released before
    /// calling into the SIMD resize / JPEG encoder.
    pub fn encode_latest(
        &self,
        processor: &mut FrameProcessor,
        options: EncodeOptions,
    ) -> Result<Option<EncodedFrame>, CaptureError> {
        let frame = match self.inner.lock() {
            Ok(slot) => slot.clone(),
            Err(_) => None,
        };
        let Some(frame) = frame else {
            return Ok(None);
        };
        processor.process_to_jpeg(frame.as_ref(), options).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{FrameFormat, MonitorBounds};
    use std::time::Duration;

    fn make_frame(index: u64) -> CapturedFrame {
        CapturedFrame {
            bounds: MonitorBounds {
                origin_x: 0,
                origin_y: 0,
                width: 64,
                height: 48,
            },
            format: FrameFormat::Bgra8,
            captured_at_ms: index,
            data: index.to_le_bytes().to_vec(),
        }
    }

    #[tokio::test]
    async fn publishing_100_frames_without_consuming_keeps_only_latest() {
        let (sender, mut receiver) = LatestFrameChannel::new();

        for index in 0..100 {
            sender.publish(make_frame(index));
        }

        assert_eq!(sender.published_frames(), 100);
        assert_eq!(sender.dropped_frames(), 99);

        let latest = receiver.recv_latest().await.expect("a frame is available");
        assert_eq!(latest.captured_at_ms, 99);
        assert_eq!(latest.data, 99u64.to_le_bytes());
        assert_eq!(sender.published_frames(), 100);
        assert_eq!(sender.dropped_frames(), 99);

        // Once the latest frame is consumed, the next publish must not be
        // counted as dropped.
        sender.publish(make_frame(100));
        assert_eq!(sender.published_frames(), 101);
        assert_eq!(sender.dropped_frames(), 99);

        let latest = receiver.recv_latest().await.expect("a frame is available");
        assert_eq!(latest.captured_at_ms, 100);
    }

    #[tokio::test]
    async fn recv_latest_waits_for_first_publish() {
        let (sender, mut receiver) = LatestFrameChannel::new();
        let publish_task = tokio::spawn(async move {
            sender.publish(make_frame(7));
            sender
        });

        let frame = receiver.recv_latest().await.expect("a frame is available");
        assert_eq!(frame.captured_at_ms, 7);
        let sender = publish_task.await.expect("publisher task should finish");
        assert_eq!(sender.published_frames(), 1);
        assert_eq!(sender.dropped_frames(), 0);
    }

    #[tokio::test]
    async fn recv_latest_never_repeats_consumed_frame_and_wakes_on_next_publish() {
        use std::time::Duration;

        let (sender, mut receiver) = LatestFrameChannel::new();
        sender.publish(make_frame(1));
        let first = receiver.recv_latest().await.expect("first frame");
        assert_eq!(first.captured_at_ms, 1);

        // With no new publish, recv_latest must keep waiting instead of
        // immediately returning the already-consumed frame again.
        let pending = tokio::time::timeout(Duration::from_millis(50), receiver.recv_latest()).await;
        assert!(
            pending.is_err(),
            "recv_latest must not repeat an already-consumed frame"
        );

        // A subsequent publish must wake the consumer and deliver the new frame.
        let publisher = sender.clone();
        let publish_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            publisher.publish(make_frame(2));
        });
        let second = tokio::time::timeout(Duration::from_secs(1), receiver.recv_latest())
            .await
            .expect("recv_latest should wake after a new publish")
            .expect("a new frame is available");
        assert_eq!(second.captured_at_ms, 2);
        publish_task.await.expect("publisher task should finish");

        // Dropping all senders ends the stream with None.
        drop(sender);
        let closed = tokio::time::timeout(Duration::from_secs(1), receiver.recv_latest())
            .await
            .expect("recv_latest should return promptly after all senders are dropped");
        assert!(
            closed.is_none(),
            "recv_latest must return None after all senders are dropped"
        );
    }

    fn raw_frame(width: u32, height: u32, fill: u8, captured_at_ms: u64) -> RawFrame {
        let stride = width as usize * 4;
        let mut data = vec![fill; stride * height as usize];
        for pixel in data.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
        RawFrame {
            bounds: MonitorBounds {
                origin_x: 0,
                origin_y: 0,
                width,
                height,
            },
            width,
            height,
            stride_bytes: stride,
            format: FrameFormat::Bgra8,
            captured_at_ms,
            data,
        }
    }

    #[test]
    fn high_res_cache_keeps_only_latest_frame() {
        let cache = HighResFrameCache::default();
        assert!(cache.latest().is_none());
        assert!(cache.try_update(raw_frame(64, 48, 10, 1)));
        assert!(cache.try_update(raw_frame(64, 48, 20, 2)));
        let latest = cache.latest().expect("cached frame");
        assert_eq!(latest.captured_at_ms, 2);
        assert_eq!(latest.data[0], 20);
    }

    #[test]
    fn high_res_cache_empty_encode_returns_none() {
        let cache = HighResFrameCache::default();
        let mut processor = FrameProcessor::new();
        let options = EncodeOptions {
            max_width: 1920,
            jpeg_quality: 70,
        };
        let result = cache
            .encode_latest(&mut processor, options)
            .expect("empty cache encode");
        assert!(result.is_none());
    }

    #[test]
    fn high_res_cache_encodes_on_demand_at_1920_without_upscale() {
        let cache = HighResFrameCache::default();
        assert!(cache.try_update(raw_frame(2560, 1600, 80, 10)));
        let mut processor = FrameProcessor::new();
        let encoded = cache
            .encode_latest(
                &mut processor,
                EncodeOptions {
                    max_width: 1920,
                    jpeg_quality: 70,
                },
            )
            .expect("encode 2560")
            .expect("cached frame");
        assert_eq!(encoded.source_width, 2560);
        assert_eq!(encoded.source_height, 1600);
        assert_eq!(encoded.target_width, 1920);
        assert_eq!(encoded.target_height, 1200);
        assert_eq!(encoded.frame.format, FrameFormat::Jpeg);
        assert!(!encoded.frame.data.is_empty());

        assert!(cache.try_update(raw_frame(640, 480, 80, 11)));
        let small = cache
            .encode_latest(
                &mut processor,
                EncodeOptions {
                    max_width: 1920,
                    jpeg_quality: 70,
                },
            )
            .expect("encode 640")
            .expect("cached frame");
        assert_eq!(small.target_width, 640);
        assert_eq!(small.target_height, 480);
    }

    #[test]
    fn high_res_cache_try_update_is_non_blocking_when_locked() {
        let cache = HighResFrameCache::default();
        let guard = cache.inner.lock().expect("lock cache");
        assert!(!cache.try_update(raw_frame(64, 48, 30, 1)));
        drop(guard);
        assert!(cache.try_update(raw_frame(64, 48, 40, 2)));
        assert!(cache.latest().is_some());
    }

    #[test]
    fn high_res_cache_latest_frame_returns_clone_until_cleared() {
        let cache = HighResFrameCache::default();
        assert!(cache.latest_frame().is_none());
        assert!(cache.try_update(raw_frame(64, 48, 50, 7)));
        let first = cache.latest_frame().expect("cached frame available");
        assert_eq!(first.width, 64);
        assert_eq!(first.height, 48);
        assert_eq!(first.captured_at_ms, 7);
        assert!(cache.try_update(raw_frame(64, 48, 60, 8)));
        let second = cache
            .latest_frame()
            .expect("latest frame replaces previous");
        assert_eq!(second.captured_at_ms, 8);
        assert!(Arc::ptr_eq(&first, &first));
        cache.clear();
        assert!(cache.latest_frame().is_none());
    }

    #[tokio::test]
    async fn recv_latest_with_tag_returns_monotonic_tags() {
        let (sender, mut receiver) = LatestFrameChannel::new();
        let seq1 = sender.publish_with_tag(make_frame(1), 7);
        let seq2 = sender.publish_with_tag(make_frame(2), 9);
        assert!(seq2 > seq1);
        let (frame, tag) = receiver.recv_latest_with_tag().await.expect("tagged frame");
        assert_eq!(frame.captured_at_ms, 2);
        assert_eq!(tag, 9);
        sender.publish(make_frame(3));
        let (frame, tag) = receiver
            .recv_latest_with_tag()
            .await
            .expect("legacy tag frame");
        assert_eq!(frame.captured_at_ms, 3);
        assert_eq!(tag, 0);
    }

    #[tokio::test]
    async fn recv_latest_for_min_tag_skips_old_tags_until_fresh_or_closed() {
        let (sender, mut receiver) = LatestFrameChannel::new();
        sender.publish_with_tag(make_frame(1), 1);
        sender.publish_with_tag(make_frame(2), 2);
        let publisher = sender.clone();
        let publish_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            publisher.publish_with_tag(make_frame(3), 3);
            tokio::time::sleep(Duration::from_millis(5)).await;
            publisher.publish_with_tag(make_frame(4), 5);
        });
        let (frame, tag) =
            tokio::time::timeout(Duration::from_secs(1), receiver.recv_latest_for_min_tag(4))
                .await
                .expect("must not block forever")
                .expect("fresh tagged frame required");
        assert_eq!(frame.captured_at_ms, 4);
        assert_eq!(tag, 5);
        publish_task.await.expect("publisher task");
        drop(sender);
        assert!(receiver.recv_latest_for_min_tag(6).await.is_none());
    }
}
