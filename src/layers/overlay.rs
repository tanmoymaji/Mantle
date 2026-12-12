use super::layer_a::LayerA;
use super::layer_c::LayerC;
use super::layer_d::LayerD;
use super::layer_f::LayerF;
use super::layer_m::LayerM;
use super::layer_s::LayerS;
use super::layer_t::LayerT;
use super::wal::{OverlayWal, WalOp};
use parking_lot::RwLock;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

/// MantleOverlay manages all the modification layers together.
pub struct MantleOverlay {
    pub layer_a: RwLock<LayerA>,
    pub layer_t: RwLock<LayerT>,
    pub layer_c: RwLock<LayerC>,
    pub layer_f: RwLock<LayerF>,
    pub layer_d: RwLock<LayerD>,
    pub layer_s: RwLock<LayerS>,
    pub wal: RwLock<Option<OverlayWal>>,
    wal_degraded: AtomicBool,
}

impl MantleOverlay {
    /// Initializes all overlay layers, including creating the `LayerC` NVMe staging file.
    /// Returns an `io::Error` if the staging directory or file cannot be created.
    pub fn new() -> io::Result<Self> {
        let start_new_ino = 1_000_000_000;
        Ok(Self {
            layer_a: RwLock::new(LayerA::new()),
            layer_t: RwLock::new(LayerT::new()),
            layer_c: RwLock::new(LayerC::new()?),
            layer_f: RwLock::new(LayerF::new(start_new_ino)),
            layer_d: RwLock::new(LayerD::new()),
            layer_s: RwLock::new(LayerS::new()),
            wal: RwLock::new(None),
            wal_degraded: AtomicBool::new(false),
        })
    }

    /// Opens a persistent NVMe state directory (`stage.bin` + `overlay.wal`).
    /// If `clear_existing` is true (e.g. a startup `resume_interrupted_flush` just committed),
    /// any stale WAL/stage data is truncated; otherwise existing WAL batches are replayed.
    pub fn with_nvme_state(
        state_dir: PathBuf,
        layer_m: &LayerM,
        clear_existing: bool,
    ) -> io::Result<Self> {
        let start_new_ino = 1_000_000_000;
        let mut wal = OverlayWal::open(&state_dir)?;
        let mut layer_c = LayerC::with_persistent_dir(state_dir)?;
        if clear_existing {
            wal.clear()?;
            layer_c.clear();
            layer_c.sync()?;
        }

        let overlay = Self {
            layer_a: RwLock::new(LayerA::new()),
            layer_t: RwLock::new(LayerT::new()),
            layer_c: RwLock::new(layer_c),
            layer_f: RwLock::new(LayerF::new(start_new_ino)),
            layer_d: RwLock::new(LayerD::new()),
            layer_s: RwLock::new(LayerS::new()),
            wal: RwLock::new(None),
            wal_degraded: AtomicBool::new(false),
        };

        if !clear_existing {
            wal.replay_into(&overlay, layer_m)?;
        }
        *overlay.wal.write() = Some(wal);
        Ok(overlay)
    }

    pub fn is_wal_degraded(&self) -> bool {
        self.wal_degraded.load(Ordering::Acquire)
    }

    pub fn log_wal(&self, ops: &[WalOp]) -> io::Result<()> {
        if self.wal_degraded.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "NVMe overlay WAL is degraded; refusing durable write",
            ));
        }
        let mut guard = self.wal.write();
        if let Some(ref mut wal) = *guard {
            if let Err(e) = wal.append_batch(ops) {
                self.wal_degraded.store(true, Ordering::Release);
                log::error!("Failed to append to NVMe overlay WAL: {}", e);
                return Err(e);
            }
        }
        Ok(())
    }

    pub fn sync_wal(&self) -> io::Result<()> {
        if self.wal_degraded.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "NVMe overlay WAL is degraded",
            ));
        }
        self.layer_c.read().sync()?;
        let guard = self.wal.read();
        if let Some(ref wal) = *guard {
            if let Err(e) = wal.sync() {
                self.wal_degraded.store(true, Ordering::Release);
                return Err(e);
            }
        }
        Ok(())
    }

    pub fn clear_wal(&self) -> io::Result<()> {
        let mut guard = self.wal.write();
        if let Some(ref mut wal) = *guard {
            wal.clear()?;
        }
        self.wal_degraded.store(false, Ordering::Release);
        Ok(())
    }
}
