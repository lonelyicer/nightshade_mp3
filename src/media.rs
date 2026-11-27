use crate::{
    error::{AppError, AppResult},
    model::{MediaInfo, MediaState},
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::{sync::watch, time};
use windows::{
    Media::Control::{
        GlobalSystemMediaTransportControlsSession as Session,
        GlobalSystemMediaTransportControlsSessionManager as Manager,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
    },
    core::RuntimeType,
};
use windows_future::IAsyncOperation;

const POLL_INTERVAL: Duration = Duration::from_secs(1);
const READ_TIMEOUT: Duration = Duration::from_secs(3);
const TICKS_PER_SECOND: f64 = 10_000_000.0;
const UNIX_EPOCH_FILETIME_MS: i64 = 11_644_473_600_000;

pub struct MediaWatcher;

impl MediaWatcher {
    pub fn start() -> watch::Receiver<MediaState> {
        let (sender, receiver) = watch::channel(MediaState::default());
        tokio::spawn(async move {
            let mut manager = None;
            let mut retrying = false;
            loop {
                // One reader and one publisher. Even if a player misses a change
                // notification or replaces its session, the next poll reads it afresh.
                let result = tokio::select! {
                    _ = sender.closed() => return,
                    result = snapshot(&mut manager) => result,
                };
                match result {
                    Ok(info) => {
                        publish(&sender, info);
                        retrying = false;
                    }
                    Err(error) => {
                        // Allow a transient error during handover, but don't leave a
                        // dead session on screen indefinitely. Reacquire on next poll.
                        manager = None;
                        if retrying {
                            publish(&sender, MediaInfo::default());
                        } else {
                            tracing::warn!(%error, "Could not read Windows media; retrying");
                        }
                        retrying = true;
                    }
                }
                time::sleep(POLL_INTERVAL).await;
            }
        });
        receiver
    }
}

fn publish(sender: &watch::Sender<MediaState>, info: MediaInfo) {
    sender.send_if_modified(|state| {
        // Some players do not update the timeline timestamp. Re-anchoring an
        // identical position every poll would keep the displayed clock at zero.
        if state.info == info {
            return false;
        }
        tracing::debug!(title = %info.title, artist = %info.artist, position = info.position,
            duration = info.duration, playing = info.playing, "Media state updated");
        state.update(info);
        true
    });
}

async fn snapshot(manager: &mut Option<Manager>) -> AppResult<MediaInfo> {
    let manager = match manager {
        Some(manager) => manager,
        None => manager.insert(finish_read(Manager::RequestAsync()?, READ_TIMEOUT).await?),
    };
    first_available(candidates(manager)?, read_session).await
}

struct Candidate<T> {
    session: T,
    current: bool,
    playing: bool,
    rate: f64,
}

fn candidates(manager: &Manager) -> AppResult<Vec<Candidate<Session>>> {
    let current = manager.GetCurrentSession().ok(); // Can be null when nothing is playing.
    let sessions = manager.GetSessions()?;
    let mut candidates = Vec::new();
    for index in 0..sessions.Size()? {
        let session = sessions.GetAt(index)?;
        let playback = session.GetPlaybackInfo().ok();
        let playing =
            playback.as_ref().and_then(|p| p.PlaybackStatus().ok()) == Some(Status::Playing);
        let rate = playback
            .and_then(|p| p.PlaybackRate().and_then(|r| r.Value()).ok())
            .filter(|r| r.is_finite() && *r > 0.0)
            .unwrap_or(1.0);
        candidates.push(Candidate {
            current: current.as_ref() == Some(&session),
            session,
            playing,
            rate,
        });
    }
    Ok(candidates)
}

async fn first_available<T, F: Future<Output = AppResult<MediaInfo>>>(
    mut candidates: Vec<Candidate<T>>,
    read: impl Fn(Candidate<T>) -> F,
) -> AppResult<MediaInfo> {
    // Current wins ties, but a paused old session must not hide a playing one.
    candidates.sort_by_key(|c| (!c.playing, !c.current));
    let mut last_error = None;
    for candidate in candidates {
        match read(candidate).await {
            Ok(info) if info.is_available() => return Ok(info),
            Ok(_) => (),
            Err(error) => last_error = Some(error),
        }
    }
    last_error.map_or_else(|| Ok(MediaInfo::default()), Err)
}

async fn finish_read<T: RuntimeType>(
    operation: IAsyncOperation<T>,
    timeout: Duration,
) -> AppResult<T> {
    match time::timeout(timeout, operation.clone()).await {
        Ok(result) => Ok(result?),
        Err(_) => {
            let _ = operation.Cancel();
            Err(AppError::Message("Windows media read timed out".into()))
        }
    }
}

async fn read_session(candidate: Candidate<Session>) -> AppResult<MediaInfo> {
    let session = candidate.session;
    // Album art isn't displayed. Never block publishing a title on a thumbnail read.
    let properties = finish_read(session.TryGetMediaPropertiesAsync()?, READ_TIMEOUT).await?;
    let (position, duration) =
        timeline(&session, candidate.playing, candidate.rate).unwrap_or_default();
    Ok(MediaInfo {
        title: properties.Title()?.to_string().trim().to_owned(),
        artist: properties.Artist()?.to_string().trim().to_owned(),
        position,
        duration,
        playing: candidate.playing,
    })
}

fn timeline(session: &Session, playing: bool, rate: f64) -> windows::core::Result<(f64, f64)> {
    let timeline = session.GetTimelineProperties()?;
    let start = timeline.StartTime()?.Duration;
    let duration =
        timeline.EndTime()?.Duration.saturating_sub(start).max(0) as f64 / TICKS_PER_SECOND;
    let mut position =
        timeline.Position()?.Duration.saturating_sub(start).max(0) as f64 / TICKS_PER_SECOND;
    if playing && let Ok(updated) = timeline.LastUpdatedTime() {
        let updated_ms = (updated.UniversalTime / 10_000).saturating_sub(UNIX_EPOCH_FILETIME_MS);
        if updated_ms > 0
            && let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH)
        {
            position += now.as_millis().saturating_sub(updated_ms as u128) as f64 / 1000.0 * rate;
        }
    }
    if duration > 0.0 {
        position = position.min(duration);
    }
    Ok((position, duration))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(title: &'static str, playing: bool, current: bool) -> Candidate<&'static str> {
        Candidate {
            session: title,
            playing,
            current,
            rate: 1.0,
        }
    }

    async fn read(candidate: Candidate<&str>) -> AppResult<MediaInfo> {
        Ok(MediaInfo {
            title: candidate.session.into(),
            playing: candidate.playing,
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn active_session_replaces_paused_current_and_does_not_survive_removal() {
        let old = || session("old", false, true);
        let new = || session("new", true, false);
        assert_eq!(
            first_available(vec![old(), new()], read)
                .await
                .unwrap()
                .title,
            "new"
        );
        assert_eq!(
            first_available(vec![old()], read).await.unwrap().title,
            "old"
        );
        assert!(!first_available(vec![], read).await.unwrap().is_available());
    }

    #[tokio::test]
    async fn a_hung_read_cannot_publish_after_the_next_snapshot() {
        let (release, wait) = std::sync::mpsc::channel();
        let slow = IAsyncOperation::<i32>::spawn(move || {
            let _ = wait.recv();
            Ok(1)
        });
        assert!(finish_read(slow, Duration::from_millis(10)).await.is_err());
        let new = IAsyncOperation::ready(Ok(2));
        assert_eq!(finish_read(new, READ_TIMEOUT).await.unwrap(), 2);
        let _ = release.send(());
    }

    #[test]
    fn unchanged_snapshot_does_not_restart_progress_clock() {
        let (tx, rx) = watch::channel(MediaState::default());
        let info = MediaInfo {
            title: "A".into(),
            playing: true,
            ..Default::default()
        };
        publish(&tx, info.clone());
        let anchor = rx.borrow().updated_at;
        publish(&tx, info);
        assert_eq!(rx.borrow().updated_at, anchor);
    }
}
