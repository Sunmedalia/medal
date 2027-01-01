//! A client-owned durable change coordinated by the session actor.
use crate::CoreError;

type Rollback = Box<dyn FnOnce() -> Result<(), CoreError> + Send>;

/// A blocking write that returns its compensating action. Neither callback may
/// re-enter the actor. The write must clean up any partial work on error.
///
/// The actor owns the commit once admitted, even if the caller drops its reply.
/// This coordinates reported errors, not process crashes or power loss.
pub struct RuntimeWrite(Box<dyn FnOnce() -> Result<Rollback, CoreError> + Send>);

impl std::fmt::Debug for RuntimeWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RuntimeWrite(..)")
    }
}

impl RuntimeWrite {
    /// Sequence two durable changes and compensate in reverse order.
    #[must_use]
    pub fn then(self, next: Self) -> Self {
        Self::new(move || {
            let first = (self.0)()?;
            let second = match (next.0)() {
                Ok(undo) => undo,
                Err(err) => return Err(compensate(err, first())),
            };
            Ok(move || {
                let b = second();
                let a = first();
                match b {
                    Ok(()) => a,
                    Err(err) => Err(compensate(err, a)),
                }
            })
        })
    }

    pub fn new<R>(write: impl FnOnce() -> Result<R, CoreError> + Send + 'static) -> Self
    where
        R: FnOnce() -> Result<(), CoreError> + Send + 'static,
    {
        Self(Box::new(|| write().map(|undo| Box::new(undo) as Rollback)))
    }
}

fn compensate(err: CoreError, rollback: Result<(), CoreError>) -> CoreError {
    match rollback {
        Ok(()) => err,
        Err(undo) => CoreError::Config {
            message: format!("{err}. Runtime write rollback failed: {undo}"),
        },
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, CoreError> + Send + 'static,
) -> Result<T, CoreError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| CoreError::Config {
            message: "runtime persistence worker terminated".into(),
        })?
}

pub(super) async fn persist(
    write: Option<RuntimeWrite>,
    append: impl Future<Output = Result<(), CoreError>>,
) -> Result<(), CoreError> {
    let Some(write) = write else {
        return append.await;
    };
    let rollback = blocking(write.0).await?;
    if let Err(err) = append.await {
        return Err(compensate(err, blocking(rollback).await));
    }
    Ok(())
}
