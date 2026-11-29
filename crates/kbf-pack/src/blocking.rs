//! Work run off the caller's task: calls that block, on the blocking pool, and work that must
//! end even when its caller stops waiting, on a task of its own.

/// Runs `work`, which blocks (a call of the pack index, a read or write of a cache file), on
/// the runtime's blocking pool and waits for it.
///
/// # Panics
/// If `work` panics, or the runtime shuts down under it: neither is an error to hand back.
pub(crate) async fn offload<T, F>(work: F) -> T
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let joined = tokio::task::spawn_blocking(work).await;
    joined.expect("a blocking pack call panicked")
}

/// Runs `work` on a task of its own and waits for it. A caller that stops waiting (its future
/// dropped) does not stop `work`, which goes on to its end.
///
/// # Panics
/// If `work` panics (the panic goes on in the caller), or the runtime shuts down under it.
pub(crate) async fn detached<T, F>(work: F) -> T
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    let joined = tokio::spawn(work).await;
    joined.unwrap_or_else(|broke| std::panic::resume_unwind(broke.into_panic()))
}
