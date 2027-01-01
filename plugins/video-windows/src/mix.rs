//! Puts together what several processes play.

use sleep_video_audio::soft_clip;

/// What one source has brought and is not mixed yet.
#[derive(Default)]
pub struct Queue {
    pub samples: Vec<f32>,
    /// Polls that have brought nothing.
    pub idle: u32,
}

/// All that can be mixed now. A source that is a little late is waited for; one
/// that is silent is not.
pub fn mix(queues: &mut [Queue]) -> Vec<f32> {
    const PATIENCE: u32 = 4;
    let ready = queues.iter().filter(|q| !q.samples.is_empty() || q.idle < PATIENCE).map(|q| q.samples.len()).min();
    let mut mixed = vec![0.0; ready.unwrap_or(0)];
    for queue in &mut *queues {
        let n = queue.samples.len().min(mixed.len());
        mixed.iter_mut().zip(queue.samples.drain(..n)).for_each(|(m, s)| *m += s);
    }
    if queues.len() > 1 {
        mixed.iter_mut().for_each(|s| *s = soft_clip(*s));
    }
    mixed
}
