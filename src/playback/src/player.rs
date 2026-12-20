use std::sync::{Arc, Weak};

use jfn_mpv::boot::VOLUME_MAX;
use jfn_mpv::{Error, Handle, Result};
use parking_lot::Mutex;

/// The mpv that playback drives, borrowed from its owner: it answers from
/// [`Player::attach`] until that owner terminates it.
#[derive(Clone, Default)]
pub struct Player {
    mpv: Arc<Mutex<Weak<Handle>>>,
    volume: Arc<Mutex<Volume>>,
}

/// The UI slider's last value and the boost it is scaled by at mpv, so a
/// boost change can re-apply without waiting for the next slider move.
#[derive(Clone, Copy)]
struct Volume {
    slider: Option<f64>,
    scale: f64,
}

impl Default for Volume {
    fn default() -> Self {
        Self {
            slider: None,
            scale: 1.0,
        }
    }
}

impl Volume {
    fn at_mpv(self) -> Option<f64> {
        self.slider
            .map(|slider| (slider * self.scale).round().min(f64::from(VOLUME_MAX)))
    }
}

impl Player {
    pub fn attach(&self, mpv: &Arc<Handle>) {
        *self.mpv.lock() = Arc::downgrade(mpv);
    }

    /// # Errors
    /// `MPV_ERROR_UNINITIALIZED` before mpv is attached and after it ends.
    pub fn mpv(&self) -> Result<Arc<Handle>> {
        self.mpv.lock().upgrade().ok_or_else(Error::uninitialized)
    }

    /// # Errors
    /// The mpv error for queueing the write.
    pub fn set_volume(&self, slider: f64) -> Result<()> {
        self.apply_volume(|volume| volume.slider = Some(slider))
    }

    /// # Errors
    /// The mpv error for queueing the write.
    pub fn set_volume_scale(&self, scale: f64) -> Result<()> {
        self.apply_volume(|volume| volume.scale = scale)
    }

    fn apply_volume(&self, change: impl FnOnce(&mut Volume)) -> Result<()> {
        let (before, after) = {
            let mut volume = self.volume.lock();
            let before = volume.at_mpv();
            change(&mut volume);
            (before, volume.at_mpv())
        };
        match after {
            Some(level) if after != before => self.mpv()?.set_volume(level),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_slider_is_scaled_by_the_boost_up_to_the_ceiling() {
        let at = |slider, scale| Volume { slider, scale }.at_mpv();
        assert_eq!(at(None, 1.5), None);
        assert_eq!(at(Some(80.0), 1.0), Some(80.0));
        assert_eq!(at(Some(50.0), 1.5), Some(75.0));
        assert_eq!(at(Some(100.0), 3.0), Some(f64::from(VOLUME_MAX)));
    }

    #[test]
    fn a_boost_before_the_slider_reports_needs_no_mpv() {
        assert!(Player::default().set_volume_scale(1.5).is_ok());
    }
}
