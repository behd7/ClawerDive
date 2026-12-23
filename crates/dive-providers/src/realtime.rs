/// Minimal contract for a full-duplex realtime multimodal provider.
///
/// Phase 1 extends this trait with connection, session configuration, frame and
/// audio streaming, function-call handling and interruption methods.
pub trait RealtimeProvider {
    /// Provider instance name from configuration (for example the key under
    /// `realtime.providers`).
    fn provider_name(&self) -> &str;

    /// Model identifier configured for this provider.
    fn model_name(&self) -> &str;
}
