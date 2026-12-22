//! The limit for what one patch may hold in memory.

use crate::error::{EditError, Rejection};

/// Bytes that a patch may load from files and paste from registers together (64 MiB).
///
/// A few bytes of a patch can name a large file, or paste a large register again and again, so the
/// size of the patch itself limits neither.
pub(crate) const MAX_STAGED_BYTES: usize = 64 * 1024 * 1024;

/// What is left of [`MAX_STAGED_BYTES`].
#[derive(Debug)]
pub(crate) struct ByteBudget {
    left: usize,
}

impl ByteBudget {
    pub(crate) const fn new(bytes: usize) -> Self {
        Self { left: bytes }
    }

    pub(crate) fn spend(&mut self, bytes: usize) -> Result<(), EditError> {
        self.left = self.left.checked_sub(bytes).ok_or_else(|| {
            EditError::rejected(
                Rejection::InvalidInput,
                format!(
                    "The files and register pastes of this patch take more than {MAX_STAGED_BYTES} bytes. Split it into smaller patches."
                ),
            )
        })?;
        Ok(())
    }
}
