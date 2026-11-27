use crate::ApiError;
use axum::{
    extract::{Request, State},
    http::{HeaderValue, StatusCode, header, uri::Authority},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::{
    collections::HashMap,
    net::IpAddr,
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::sync::{Semaphore, SemaphorePermit};

const WINDOW: Duration = Duration::from_secs(60);
const CREATIONS_PER_PEER: u16 = 60;
const CREATIONS_GLOBAL: u16 = 600;
const CREATIONS_IN_FLIGHT: usize = 16;
const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'";

pub(crate) struct CreationLimits {
    window: Mutex<CreationWindow>,
    in_flight: Semaphore,
}

struct CreationWindow {
    started: Instant,
    total: u16,
    by_peer: HashMap<IpAddr, u16>,
}

impl CreationLimits {
    pub(crate) fn new() -> Self {
        Self {
            window: Mutex::new(CreationWindow {
                started: Instant::now(),
                total: 0,
                by_peer: HashMap::new(),
            }),
            in_flight: Semaphore::new(CREATIONS_IN_FLIGHT),
        }
    }

    pub(crate) fn acquire(&self, peer: IpAddr) -> Result<SemaphorePermit<'_>, ApiError> {
        let permit = self
            .in_flight
            .try_acquire()
            .map_err(|_| ApiError::retry_later("creation_busy", "1"))?;
        let mut window = self
            .window
            .lock()
            .unwrap_or_else(|error| error.into_inner());

        if window.started.elapsed() >= WINDOW {
            window.started = Instant::now();
            window.total = 0;
            window.by_peer.clear();
        }
        if window.total >= CREATIONS_GLOBAL {
            return Err(ApiError::retry_later("creation_rate_limited", "60"));
        }

        // The socket peer cannot be replaced by a client-supplied forwarding header.
        let used = window.by_peer.entry(peer.to_canonical()).or_default();
        if *used >= CREATIONS_PER_PEER {
            return Err(ApiError::retry_later("creation_rate_limited", "60"));
        }
        *used += 1;
        window.total += 1;
        Ok(permit)
    }
}

pub(crate) async fn protect(
    State(loopback): State<bool>,
    request: Request,
    next: Next,
) -> Response {
    let mut response = if loopback && !request_targets_loopback(&request) {
        ApiError::new(StatusCode::BAD_REQUEST, "invalid_host").into_response()
    } else {
        next.run(request).await
    };
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    response
}

fn request_targets_loopback(request: &Request) -> bool {
    let authority = request.uri().authority();
    if authority.is_some_and(|value| !is_loopback_host(value)) {
        return false;
    }
    match request.headers().get(header::HOST) {
        Some(value) => value
            .to_str()
            .ok()
            .and_then(|text| text.parse::<Authority>().ok())
            .is_some_and(|value| is_loopback_host(&value)),
        None => authority.is_some(),
    }
}

fn is_loopback_host(authority: &Authority) -> bool {
    let host = authority.host();
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.trim_end_matches('.').eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.to_canonical().is_loopback())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creation_budget_limits_each_peer_and_the_process() {
        let limits = CreationLimits::new();
        for suffix in 1..=10 {
            let peer = IpAddr::from([192, 0, 2, suffix]);
            for _ in 0..CREATIONS_PER_PEER {
                assert!(limits.acquire(peer).is_ok());
            }
            let mapped = IpAddr::V6(std::net::Ipv4Addr::new(192, 0, 2, suffix).to_ipv6_mapped());
            assert_eq!(
                limits.acquire(mapped).err().unwrap().code,
                "creation_rate_limited"
            );
        }

        let other = IpAddr::from([192, 0, 2, 11]);
        assert_eq!(
            limits.acquire(other).err().unwrap().code,
            "creation_rate_limited"
        );
        limits.window.lock().unwrap().started -= WINDOW;
        assert!(limits.acquire(other).is_ok());
    }

    #[test]
    fn creation_slot_is_released_when_a_request_finishes() {
        let limits = CreationLimits::new();
        let peer = IpAddr::from([127, 0, 0, 1]);
        let mut permits = (0..CREATIONS_IN_FLIGHT)
            .map(|_| limits.acquire(peer).ok().unwrap())
            .collect::<Vec<_>>();

        assert_eq!(limits.acquire(peer).err().unwrap().code, "creation_busy");
        drop(permits.pop());
        assert!(limits.acquire(peer).is_ok());
    }
}
