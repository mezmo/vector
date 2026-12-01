use metrics::counter;
use vector_lib::NamedInternalEvent;
use vector_lib::internal_event::InternalEvent;

/// A connection that the SSRF guard rejects because its target is in a restricted range.
#[derive(Debug, NamedInternalEvent)]
pub struct SsrfGuardBlocked<'a> {
    pub host: &'a str,
}

impl InternalEvent for SsrfGuardBlocked<'_> {
    fn emit(self) {
        warn!(
            message = "Request to a restricted address blocked by the SSRF guard.",
            host = %self.host,
            internal_log_rate_limit = true,
        );
        // The host stays out of the tags: a templated URI can produce any number of them.
        counter!("ssrf_guard_blocked_total").increment(1);
    }
}

/// A connection that the SSRF guard lets through in shadow mode, and rejects when enforced.
#[derive(Debug, NamedInternalEvent)]
pub struct SsrfGuardWouldBlock<'a> {
    pub host: &'a str,
}

impl InternalEvent for SsrfGuardWouldBlock<'_> {
    fn emit(self) {
        warn!(
            message = "Request to a restricted address would be blocked by the SSRF guard.",
            host = %self.host,
            internal_log_rate_limit = true,
        );
        // The host stays out of the tags, as for `SsrfGuardBlocked`.
        counter!("ssrf_guard_would_block_total").increment(1);
    }
}
