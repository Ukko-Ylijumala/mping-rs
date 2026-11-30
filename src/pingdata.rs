// Copyright (c) 2025-2026 Mikko Tanner. All rights reserved.
// Licensed under the MIT License or the Apache License, Version 2.0.
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::{
    asinfo::lookup_as,
    hopcount::{determine_hops, estimate_hops},
    latencywin::LatencyWindow,
    pmtu::determine_pmtu,
    strings::*,
    structs::QueryResponse,
    traceroute::{HopKind, TraceEnd, TraceHop},
    utils::{
        HistogramBucket, human_duration, make_histogram_buckets, reverse_name, truncate_chars,
    },
};
use hickory_resolver::{Resolver, name_server::TokioConnectionProvider};
use itertools::Itertools;
use miniutils::{Capped, templater};
use parking_lot::RwLock;
use ratatui::{
    style::Stylize,
    text::{Line, Span},
};
use std::{
    collections::VecDeque,
    fmt,
    net::IpAddr,
    ops::Index,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use surge_ping::{IcmpPacket, SurgeError};
use timesince::TimeSinceEpoch;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const MICROS_PER_MILLI: f64 = 1e3;
const DEFAULT_WIN: usize = 10; // Window size (N packets) for recent history analysis
const FLAP_THRESH: usize = 4; // Number of up/down transitions to consider "flappy"
const LOSSY_THRESH: f64 = 0.5; // Packet loss % to consider "lossy"
const LAGGY_FACTOR: f64 = 2.0; // Multiplier over historical mean to consider "laggy"
const SPEED_KM_S: f64 = 204e3; // Approx speed of light in fiber (204 000 km/s)
const STRETCH_FACTOR: f64 = 1.3; // Inflation factor to account for non-direct paths etc
const LATENCY_FLOOR: f64 = 2e-4; // 0.2 ms baseline latency floor (non-propagation)
const BAND_SIZE_KM: f64 = 100.0; // Quantize to nearest 100km

/// Global creation counter behind [PingTarget::added_order].
static ADD_ORDER: AtomicU64 = AtomicU64::new(0);
/// RTT samples shown in the TUI graph; also the size of the reply send-time ring.
pub(crate) const GRAPH_SAMPLES: usize = 180; // 3 minutes @ default interval
const OUTAGE_THRESH: u32 = 3; // consecutive misses before an outage is declared
const EVENT_CAP: usize = 100; // per-target event ring capacity
const TRACE_NAME_MAX: usize = 40; // PTR column cap in the traceroute popup
const TTL_CONFIRM: u32 = 2; // consecutive replies with a new TTL before a route change is declared

#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) enum PingStatus {
    Ok,
    Timeout,
    NotReachable,
    Error(String),
    Laggy,
    Lossy,
    Flappy,
    Paused,
    Resuming,
    Stopped,
    #[default]
    None,
}

impl fmt::Display for PingStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PingStatus::Ok => write!(f, "OK"),
            PingStatus::Timeout => write!(f, "{TIMEOUT}"),
            PingStatus::NotReachable => write!(f, "{UNREACH}"),
            PingStatus::Error(_) => write!(f, "error"),
            PingStatus::Laggy => write!(f, "laggy"),
            PingStatus::Lossy => write!(f, "lossy"),
            PingStatus::Flappy => write!(f, "flapping"),
            PingStatus::Paused => write!(f, "{PAUSED}"),
            PingStatus::Resuming => write!(f, "{RESUMED}"),
            PingStatus::Stopped => write!(f, "{STOPPED}"),
            PingStatus::None => write!(f, "{MISSING}"),
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct PingTargetInner {
    pub sent: u64,
    pub recv: u64,
    /**
    Probes that timed out. Kept apart from `sent - recv`, which also counts
    probes still in flight: only this lets the loss display tell a genuine
    loss from a reply that simply hasn't arrived yet.
    */
    pub lost: u64,
    /// RTTs in microseconds (rolling window)
    pub rtts: LatencyWindow,
    /// Detailed history of recent sent/received packets
    pub recent: PacketHistory,
    /**
    Raw last known status from pinging. Set by [PingTarget::update_stats] to:
    - [PingStatus::Ok]
    - [PingStatus::Timeout]
    - [PingStatus::Error]

    and by the pause/resume/stop/reset paths to [PingStatus::Paused],
    [PingStatus::Resuming], [PingStatus::Stopped] or [PingStatus::None].
    Results for probes outside the current monitored epoch don't overwrite it.

    For derived statuses like [PingStatus::Laggy], [PingStatus::Lossy],
    etc, use [PingTarget::effective_status] instead.
    */
    raw_status: PingStatus,
    /// Authoritative last sent sequence number
    pub last_seq: u16,
    /// Authoritative last sent timestamp. Will be slightly before actual send time. The
    /// difference can be calculated from [PacketRecord] (with the same sequence number).
    pub last_sent: Option<Instant>,
    /**
    Next ICMP sequence number to use. Deliberately decoupled from `sent`:
    `sent` is decremented on send errors, so deriving seq from it could hand
    out a sequence number that is still in flight, which surge-ping rejects
    as an identical request.
    */
    pub next_seq: u16,
    /// Outage accounting and the per-target event timeline.
    pub tracker: EventTracker,
    /**
    Send times of the last [GRAPH_SAMPLES] *answered* probes, pushed in
    lockstep with `rtts` so the graph can label its real time span (lost
    probes leave no RTT sample, so samples x interval understates it).
    */
    reply_sent: VecDeque<Instant>,
    /**
    When stats were last reset. Results for probes sent before it are
    dropped entirely: their `sent` increment was wiped by the reset, so
    counting a late reply (recv > sent) or undoing `sent` on a late send
    error (undercount) would corrupt the fresh counters.
    */
    reset_at: Option<Instant>,
}

impl PingTargetInner {
    /// Whether recent packet loss of las N packets exceeds the specified % threshold.
    #[inline]
    pub fn is_lossy(&self, n: usize, threshold: f64) -> bool {
        self.recent.recent_losses(n) as f64 / n as f64 >= threshold
    }

    /// Whether last N results show at least `threshold` transitions between up/down.
    #[inline]
    pub fn is_flappy(&self, n: usize, threshold: usize) -> bool {
        self.recent.recent_transitions(n) >= threshold
    }

    /// Whether recent N RTTs are significantly above historical mean.
    /// `factor` is a multiplier (e.g. `2.0` means "twice as high").
    #[inline]
    pub fn is_laggy(&self, n: usize, factor: f64) -> Result<bool, String> {
        let long_mean: f64 = self.rtts.mean().unwrap_or(0.0);
        let recent_mean: Duration = self.recent.mean(Some(n))?;
        Ok(recent_mean.as_micros() as f64 > long_mean * factor)
    }

    /**
    Whether this target is (currently) considered unreachable. Logic:
    - If [DEFAULT_WIN] packets have been sent and none received -> unreachable
    - If last [DEFAULT_WIN] * 5 packets were all lost -> unreachable
    - Errors are NOT considered as unreachable.
    */
    #[inline]
    pub fn is_unreachable(&self) -> bool {
        if matches!(
            self.raw_status,
            PingStatus::Error(_) | PingStatus::Paused | PingStatus::Resuming
        ) {
            return false;
        }
        if self.sent as usize > DEFAULT_WIN && self.recv == 0 {
            return true;
        } else if self.recent.len() > DEFAULT_WIN {
            let num: usize = (DEFAULT_WIN * 5).min(self.recent.len());
            if self.recent.recent_losses(num) == num {
                return true;
            }
        }
        false
    }

    /// Determine the effective status of this target based on recent history analysis.
    /// Does NOT return "paused" or "stopped" states (as that requires access to parent).
    #[inline]
    pub fn effective_status(&self) -> PingStatus {
        if self.raw_status == PingStatus::Timeout && self.is_unreachable() {
            return PingStatus::NotReachable;
        }

        match &self.raw_status {
            PingStatus::Ok | PingStatus::Timeout => {
                if self.is_flappy(DEFAULT_WIN, FLAP_THRESH) {
                    PingStatus::Flappy
                } else if self.is_lossy(DEFAULT_WIN, LOSSY_THRESH) {
                    PingStatus::Lossy
                } else if self.is_laggy(DEFAULT_WIN, LAGGY_FACTOR).unwrap_or(false) {
                    PingStatus::Laggy
                } else {
                    self.raw_status.clone()
                }
            }
            _ => self.raw_status.clone(),
        }
    }
}

/**
This struct represents a single ping target with its associated data and state.
### Field descriptions:
- `addr`: IP address of the target.
- `rev`: Reverse DNS name of the target.
- `data`: Inner data containing statistics and history (protected by a [RwLock]).
- `paused`: Atomic boolean indicating whether pinging is paused for this target.
- `cancel`: Cancellation token to signal a permanent stop. Setting this will
  abort the (spawned) ping task, which currently is irreversible.
- `resumed`: Wakes the (sleeping) ping task when a paused target is resumed.
- `hops`: Last known hop count query response (protected by a [RwLock]).
- `ptr`: Last known PTR record query response (protected by a [RwLock]).
- `rev_ptr`: Last known reverse PTR record query response (protected by a [RwLock]).
- `asinfo`: Last known origin AS (Team Cymru) query response (protected by a [RwLock]).
- `pmtu`: Last known path MTU discovery response (protected by a [RwLock]).
- `trace`: The latest traceroute run, hops filled in live (protected by a [RwLock]).
- `hostname`: The host or DNS name this target was resolved from, if any.
- `added_order`: Monotonic creation stamp. The target list can be re-sorted
  physically (column sorting in the UI); sorting by this restores the original
  insertion order at any point, surviving runtime adds and removals.
*/
#[derive(Debug)]
pub(crate) struct PingTarget {
    pub addr: IpAddr,
    pub rev: String,
    pub added_order: u64,
    pub data: RwLock<PingTargetInner>,
    paused: AtomicBool,
    cancel: CancellationToken,
    resumed: Notify,
    hops: RwLock<QueryResponse>,
    ptr: RwLock<QueryResponse>,
    rev_ptr: RwLock<QueryResponse>,
    asinfo: RwLock<QueryResponse>,
    pmtu: RwLock<QueryResponse>,
    trace: RwLock<TraceState>,
    hostname: OnceLock<Arc<str>>,
}

impl PingTarget {
    /**
    Create a new [PingTarget] for the specified IP address.

    ### Args:
    - `histsize` specifies the size of the full RTT latency window.
    - `detailed` specifies the number of recent more detailed packet stats to keep.
    - `paused` specifies whether the target should be created in paused state (meaning,
      the spawned ping task will sleep until `paused` is set to `false`).
    */
    pub fn new(addr: IpAddr, histsize: usize, detailed: usize, paused: bool) -> Self {
        let mut data = PingTargetInner {
            rtts: LatencyWindow::new(histsize),
            recent: PacketHistory::new(detailed),
            tracker: EventTracker::new(paused),
            ..Default::default()
        };
        if paused {
            data.raw_status = PingStatus::Paused;
        }
        Self {
            addr,
            rev: reverse_name(&addr),
            added_order: ADD_ORDER.fetch_add(1, Ordering::Relaxed),
            data: data.into(),
            hops: QueryResponse::default().into(),
            ptr: QueryResponse::default().into(),
            rev_ptr: QueryResponse::default().into(),
            asinfo: QueryResponse::default().into(),
            pmtu: QueryResponse::default().into(),
            trace: TraceState::default().into(),
            paused: AtomicBool::new(paused),
            cancel: CancellationToken::new(),
            resumed: Notify::new(),
            hostname: OnceLock::new(),
        }
    }

    /**
    Update statistics based on the result of a ping attempt and the associated packet record.

    NOTE: locks the inner `data` for writing.
    */
    pub async fn update_stats(
        &self,
        res: Result<(IcmpPacket, Duration), SurgeError>,
        mut rec: PacketRecord,
    ) {
        let mut inner = self.data.write();
        if inner.reset_at.is_some_and(|t| rec.sent < t) {
            return; // probe predates the last stats reset
        }
        let mut ttl_update = TtlUpdate::None;
        let status: PingStatus = match res {
            Ok((pkt, dur)) => {
                inner.recv += 1;
                inner.rtts.push(dur.as_micros() as u32);
                if inner.reply_sent.len() >= GRAPH_SAMPLES {
                    inner.reply_sent.pop_front();
                }
                inner.reply_sent.push_back(rec.sent);
                rec.set_rtt(dur);
                inner.tracker.record_success(rec.sent);
                // IPv4 replies carry the IP header TTL; surge-ping doesn't surface the v6 hop limit
                let ttl: Option<u8> = match &pkt {
                    IcmpPacket::V4(p) => p.get_ttl(),
                    IcmpPacket::V6(_) => None,
                };
                ttl_update = inner.tracker.record_ttl(rec.sent, ttl);
                PingStatus::Ok
            }
            Err(e) => match e {
                SurgeError::Timeout { .. } => {
                    inner.lost += 1;
                    inner.tracker.record_miss(rec.sent);
                    PingStatus::Timeout
                }
                _ => {
                    /*
                    The OS refusing the send (no route, network down) means the
                    target is unreachable from here: an outage as far as uptime
                    is concerned. Internal errors (IdenticalRequests etc) are
                    not, or they could fake one.
                    */
                    if matches!(e, SurgeError::IOError(_)) {
                        inner.tracker.record_miss(rec.sent);
                    }
                    // Don't count errors, as the packet was never sent. Saturating,
                    // because a stats reset may race with an in-flight ping.
                    inner.sent = inner.sent.saturating_sub(1);
                    PingStatus::Error(e.to_string())
                }
            },
        };
        /*
        Counters and history take every result, but the status only follows
        probes of the current monitored epoch: one still in flight across a
        pause/stop (or sent before the last resume) would otherwise replace
        `Paused` / `Stopped` / `Resuming` with a stale `Ok` / `Timeout`.
        */
        if inner.tracker.is_current(rec.sent) {
            inner.raw_status = status;
        }
        inner.recent.push(rec);
        drop(inner);

        /*
        A first or changed reply TTL gives the hop count for free, so keep the
        on-demand `hops` slot (Enter / `determine_hops`) in sync with it. Done
        after releasing `data`: `hops` is a separate lock and nothing nests the two.
        */
        if let TtlUpdate::First(ttl) | TtlUpdate::Changed(_, ttl) = ttl_update {
            *self.hops.write() = QueryResponse::Count(estimate_hops(ttl) as u64);
        }
    }

    /**
    Set the (DNS/host) name associated with this target.
    Returns `true` if set successfully, `false` if it was already set.

    NOTE: the name can only be set once.
    */
    pub fn set_name(&self, name: Arc<str>) -> bool {
        self.hostname.set(name).is_ok()
    }

    /// Get the (DNS/host) name associated with this target, if any.
    #[inline]
    pub fn name(&self) -> Option<Arc<str>> {
        self.hostname.get().cloned()
    }

    /// Try to determine the hop count (distance) to this target. Blocking.
    pub fn determine_hops(&self, timeout: Duration) {
        if self.is_stopped() {
            return;
        }
        match determine_hops(self.addr, timeout, false) {
            Ok((h, _)) => *self.hops.write() = QueryResponse::Count(h as u64),
            Err(e) => *self.hops.write() = QueryResponse::Error(e),
        };
    }

    /// Get the last known hop count query response for this target, if any.
    pub fn hops(&self) -> QueryResponse {
        self.hops.read().clone()
    }

    /// Try to discover the path MTU to this target. Blocking, several probes.
    pub fn determine_pmtu(&self, timeout: Duration) {
        if self.is_stopped() {
            return;
        }
        *self.pmtu.write() = match determine_pmtu(self.addr, timeout, false) {
            Ok(p) if p.blackhole => QueryResponse::Text(p.to_string()),
            Ok(p) => QueryResponse::Count(p.mtu as u64),
            Err(e) => QueryResponse::Error(e),
        };
    }

    /// Get the last known path MTU discovery response for this target, if any.
    pub fn pmtu(&self) -> QueryResponse {
        self.pmtu.read().clone()
    }

    /**
    Begin a traceroute run: the previous one is discarded. Returns `false`
    (and changes nothing) if a run is already in progress.

    NOTE: locks the field `trace` for writing.
    */
    pub fn trace_begin(&self) -> bool {
        let mut trace = self.trace.write();
        if trace.status == TraceStatus::Running {
            return false;
        }
        *trace = TraceState {
            hops: Vec::new(),
            status: TraceStatus::Running,
            started: Some(TimeSinceEpoch::new()),
        };
        true
    }

    /// Record a hop of the running traceroute (annotations arrive later).
    pub fn trace_push(&self, hop: TraceHop) {
        self.trace.write().hops.push(TraceHopInfo {
            hop,
            name: QueryResponse::None,
            asinfo: QueryResponse::None,
        });
    }

    /// Attach the PTR name and origin AS to the hop with the given TTL.
    pub fn trace_annotate(&self, ttl: u8, name: QueryResponse, asinfo: QueryResponse) {
        if let Some(h) = self.trace.write().hops.iter_mut().find(|h| h.hop.ttl == ttl) {
            h.name = name;
            h.asinfo = asinfo;
        }
    }

    /// Close the running traceroute with its outcome.
    pub fn trace_finish(&self, result: Result<TraceEnd, String>) {
        self.trace.write().status = match result {
            Ok(end) => TraceStatus::Done(end),
            Err(e) => TraceStatus::Error(e),
        };
    }

    /// Snapshot of the latest traceroute run.
    pub fn trace(&self) -> TraceState {
        self.trace.read().clone()
    }

    /**
    Render the latest traceroute as popup lines: a title with the run's
    status, then one line per hop - TTL, RTT, address, PTR name and origin
    AS (the last two filled in asynchronously, `...` until then).
    */
    pub fn trace_lines(&self) -> Vec<Line<'static>> {
        let trace: TraceState = self.trace();
        let mut lines: Vec<Line<'static>> = Vec::with_capacity(trace.hops.len() + 3);

        let status: Span<'static> = match &trace.status {
            TraceStatus::None => Span::raw(TRACE_NONE).dim(),
            TraceStatus::Running => Span::raw(TRACE_RUNNING).yellow(),
            TraceStatus::Done(end) => Span::raw(end.to_string()).light_green(),
            TraceStatus::Error(e) => Span::raw(format!("E: {e}")).light_red(),
        };
        lines.push(Line::from_iter([
            Span::raw(templater!(TRACE_TITLE, self.to_string())).bold(),
            Span::raw(" - "),
            status,
        ]));
        if let Some(started) = &trace.started {
            lines.push(Line::from(format!("{TRACE_STARTED} {started}")).dim());
        }
        lines.push(Line::default());

        // column widths follow the content; every hop line stays aligned
        let addr_w: usize = trace
            .hops
            .iter()
            .filter_map(|h| h.hop.addr)
            .map(|a| a.to_string().len())
            .max()
            .unwrap_or(1);
        // in chars, not bytes: `{:<w$}` pads by char count, and PTR names may be non-ASCII
        let name_w: usize = trace
            .hops
            .iter()
            .map(|h| h.name_str().chars().count())
            .max()
            .unwrap_or(1)
            .min(TRACE_NAME_MAX);

        for h in &trace.hops {
            let ttl: String = format!("{:>2}  ", h.hop.ttl);
            if h.hop.kind == HopKind::Silent {
                lines.push(Line::from_iter([Span::raw(ttl), Span::raw("*").dim()]));
                continue;
            }
            let rtt: String = h
                .hop
                .rtt
                .map_or_else(String::new, |d| format!("{:>9.3} ms", d.as_secs_f64() * 1e3));
            let addr: String = h.hop.addr.map_or_else(String::new, |a| a.to_string());
            let mut name: String = h.name_str().to_string();
            truncate_chars(&mut name, TRACE_NAME_MAX);
            let fixed: String = format!("{ttl}{rtt}  {addr:<addr_w$}  {name:<name_w$}  ");
            let asn: Span<'static> = match &h.asinfo {
                QueryResponse::As(a) => Span::raw(a.short()).cyan(),
                QueryResponse::None => Span::raw(TRACE_PENDING).dim(),
                _ => Span::raw("-").dim(),
            };
            let line = Line::from_iter([Span::raw(fixed), asn]);
            lines.push(match h.hop.kind {
                HopKind::Target => line.light_green().bold(),
                HopKind::Unreachable => line.light_red(),
                _ => line,
            });
        }
        lines
    }

    /**
    Try to resolve the PTR record and the reverse of it for this target.

    NOTE: locks the fields `ptr` and `rev_ptr` for writing.
    */
    pub async fn resolve_ptr(&self, res: &Resolver<TokioConnectionProvider>) {
        // First, resolve PTR
        match res.reverse_lookup(self.addr).await {
            Ok(resp) => {
                let names: Vec<String> = resp
                    .iter()
                    .map(|r| r.to_string().trim_end_matches('.').to_string())
                    .collect();
                match names.len() {
                    0 => {
                        *self.ptr.write() = QueryResponse::Empty;
                        *self.rev_ptr.write() = QueryResponse::ErrorStr(ERR_PTR_EMPTY);
                    }

                    1 => {
                        let name = &names[0];
                        *self.ptr.write() = QueryResponse::Text(name.to_string());

                        // Now resolve A/AAAA for the PTR name
                        match res.lookup_ip(name).await {
                            Ok(ip_resp) => {
                                let ips: Vec<IpAddr> = ip_resp.iter().collect();
                                *self.rev_ptr.write() = if ips.is_empty() {
                                    QueryResponse::Empty
                                } else if ips.len() == 1 {
                                    QueryResponse::IpAddr(ips[0])
                                } else {
                                    QueryResponse::MultiIp(ips)
                                };
                            }

                            Err(e) => {
                                *self.rev_ptr.write() = QueryResponse::Error(e.to_string());
                            }
                        }
                    }

                    _ => {
                        *self.ptr.write() = QueryResponse::Text(names.join(", "));
                        *self.rev_ptr.write() = QueryResponse::TextStr(WARN_PTR_MANY); // TODO: handle multiple PTRs
                    }
                }
            }

            Err(e) => {
                *self.ptr.write() = QueryResponse::Error(e.to_string());
                *self.rev_ptr.write() = QueryResponse::ErrorStr(ERR_PTR_FAILED);
            }
        }
    }

    /**
    Get the last known PTR query response for this target, if any.

    NOTE: locks the field `ptr` for reading.
    */
    pub fn ptr(&self) -> QueryResponse {
        self.ptr.read().clone()
    }

    /**
    Get the last known reverse-of-PTR query response for this target, if any.

    NOTE: locks the field `rev_ptr` for reading.
    */
    pub fn rev_ptr(&self) -> QueryResponse {
        self.rev_ptr.read().clone()
    }

    /**
    Try to look up the origin AS (Team Cymru IP-to-ASN service) for this target.

    NOTE: locks the field `asinfo` for writing.
    */
    pub async fn resolve_as(&self, res: &Resolver<TokioConnectionProvider>) {
        let resp = lookup_as(res, self.addr).await;
        *self.asinfo.write() = resp;
    }

    /**
    Get the last known origin AS query response for this target, if any.

    NOTE: locks the field `asinfo` for reading.
    */
    pub fn asinfo(&self) -> QueryResponse {
        self.asinfo.read().clone()
    }

    /**
    Reset all statistics for this target as if it was never pinged.

    NOTE: locks the inner `data` for writing.
    */
    pub fn reset_stats(&self) {
        // a stopped target stays excluded from monitored time after a reset
        let paused: bool = self.is_paused() || self.is_stopped();
        let mut data = self.data.write();
        data.sent = 0;
        data.recv = 0;
        data.lost = 0;
        data.rtts.clear();
        data.recent.clear();
        data.raw_status = PingStatus::None;
        data.last_seq = 0;
        data.last_sent = None;
        data.reply_sent.clear();
        data.reset_at = Some(Instant::now());
        /*
        `next_seq` is deliberately NOT reset: pings may still be in flight,
        and re-issuing their sequence numbers makes surge-ping reject the
        new ones as identical requests.
        */
        data.tracker.clear(paused);
    }

    /// Whether pinging currently paused for this target is.
    #[inline]
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /**
    Pause pinging for this target.

    NOTE: locks the inner `data` for writing.
    */
    pub fn pause(&self) {
        if !self.is_stopped() && !self.is_paused() {
            self.paused.store(true, Ordering::Relaxed);
            let mut data = self.data.write();
            data.raw_status = PingStatus::Paused;
            data.tracker.pause();
        }
    }

    /**
    Resume pinging for this target.

    NOTE: locks the inner `data` for writing.
    */
    pub fn resume(&self) {
        if !self.is_stopped() && self.is_paused() {
            self.paused.store(false, Ordering::Relaxed);
            let mut data = self.data.write();
            data.raw_status = PingStatus::Resuming;
            data.tracker.resume();
            self.resumed.notify_one();
        }
    }

    /**
    Toggle paused state for this target.

    NOTE: locks the inner `data` for writing.
    */
    pub fn toggle_pause(&self) {
        if !self.is_stopped() {
            let was_paused: bool = self.paused.fetch_xor(true, Ordering::Relaxed);
            let mut data = self.data.write();
            if was_paused {
                data.raw_status = PingStatus::Resuming;
                data.tracker.resume();
                self.resumed.notify_one();
            } else {
                data.raw_status = PingStatus::Paused;
                data.tracker.pause();
            }
        }
    }

    /// Whether pinging this target has been stopped.
    #[inline]
    pub fn is_stopped(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Whether pinging this target has been stopped.
    /// Async version for tokio::select! to `await` on it.
    pub async fn is_stopped_async(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Completes when this target is stopped. Unlike [Self::is_stopped_async],
    /// this actually waits, so a sleeping `select!` wakes up on it.
    pub async fn stopped(&self) {
        self.cancel.cancelled().await
    }

    /**
    Completes when this target is resumed from pause. [Notify::notify_one]
    stores a permit if nobody is waiting yet, so a resume racing the caller's
    `is_paused()` check isn't lost; a stale permit costs one spurious wakeup,
    hence callers must re-check [Self::is_paused] afterwards.
    */
    pub async fn resumed(&self) {
        self.resumed.notified().await
    }

    /**
    Permanently stop pinging this target. Ping task will abort.

    NOTE: locks the inner `data` for writing.
    */
    pub fn stop(&self) {
        let was_stopped: bool = self.is_stopped();
        self.cancel.cancel();
        let mut data = self.data.write();
        data.raw_status = PingStatus::Stopped;
        if !was_stopped {
            data.tracker.stop();
        }
    }

    /**
    Whether this target is (currently) considered unreachable.

    NOTE: a stopped or paused target is never "unreachable" in this context.

    NOTE: may lock the inner `data` for reading.
    */
    #[inline]
    pub fn is_unreachable(&self) -> bool {
        if self.is_stopped() || self.is_paused() {
            return false;
        }
        self.data.read().is_unreachable()
    }

    /**
    Whether recent packet loss is above the default threshold.

    NOTE: locks the inner `data` for reading.
    */
    pub fn is_lossy(&self) -> bool {
        self.data.read().is_lossy(DEFAULT_WIN, LOSSY_THRESH)
    }

    /**
    Whether recent packet history shows flappiness (frequent up/down transitions)

    NOTE: locks the inner `data` for reading.
    */
    pub fn is_flappy(&self) -> bool {
        self.data.read().is_flappy(DEFAULT_WIN, FLAP_THRESH)
    }

    /**
    Whether recent RTTs are significantly above historical mean.

    NOTE: locks the inner `data` for reading.
    */
    pub fn is_laggy(&self) -> bool {
        self.data.read().is_laggy(DEFAULT_WIN, LAGGY_FACTOR).unwrap_or_default()
    }

    /**
    Determine the effective status of this target, considering pauses,
    stops, and recent history analysis. Can return all states.

    NOTE: may lock the inner `data` for reading.
    */
    pub fn effective_status(&self) -> PingStatus {
        if self.is_stopped() {
            return PingStatus::Stopped;
        }
        if self.is_paused() {
            return PingStatus::Paused;
        }
        self.data.read().effective_status()
    }

    /**
    Smoothed inter-arrival jitter (RFC 3550 style) as a formatted string
    in milliseconds.

    NOTE: locks the inner `data` for reading.
    */
    pub fn jitter_str(&self) -> String {
        match self.data.read().rtts.jitter() {
            Ok(j) => format!("{:.2} ms", j / MICROS_PER_MILLI),
            Err(_) => MISSING.to_string(),
        }
    }

    /**
    Get a display snapshot of this target's outage accounting.

    NOTE: locks the inner `data` for reading.
    */
    pub fn outage_summary(&self) -> OutageSummary {
        self.data.read().tracker.summary()
    }

    /**
    Get a clone of this target's recorded event timeline, oldest first.

    NOTE: locks the inner `data` for reading.
    */
    pub fn recent_events(&self) -> Vec<TargetEvent> {
        self.data.read().tracker.events().cloned().collect()
    }

    /**
    Get recent RTT samples as `(index, value)` pairs for graphing.
    Values are in milliseconds.

    `n` specifies the maximum number of samples to return, but
    less than `n` may be returned if fewer samples are available.

    NOTE: locks the inner `data` for reading.
    */
    pub fn get_recent_rtts(&self, n: usize) -> Vec<(f64, f64)> {
        self.get_recent_rtts_and_span(n).0
    }

    /**
    Like [Self::get_recent_rtts], plus the time span the returned samples
    actually cover: the age of the oldest sample's probe (lost probes stretch
    it beyond samples x interval). The span is `None` without samples, or if
    `n` exceeds [GRAPH_SAMPLES] (no send times kept that far back).

    NOTE: locks the inner `data` for reading (once, so both are consistent).
    */
    pub fn get_recent_rtts_and_span(&self, n: usize) -> (Vec<(f64, f64)>, Option<Duration>) {
        let data = self.data.read();
        let rtts: Vec<u32> = data.rtts.recent_samples(n).unwrap_or_else(|_| vec![]);
        let span: Option<Duration> = match rtts.len() {
            0 => None,
            k => data
                .reply_sent
                .len()
                .checked_sub(k)
                .and_then(|i| data.reply_sent.get(i))
                .map(|t| t.elapsed()),
        };
        drop(data);

        let rtts: Vec<(f64, f64)> = rtts
            .iter()
            .enumerate()
            .map(|(i, &rtt)| (i as f64, rtt as f64 / MICROS_PER_MILLI)) // x: index, y: ms
            .collect();
        (rtts, span)
    }

    /**
    Get RTT histogram buckets for recent N samples.

    `n` specifies the maximum number of samples to return, but
    less than `n` may be returned if fewer samples are available.

    This will call [PingTarget::get_recent_rtts] internally, so if you
    already have the RTT data, consider using [make_histogram_buckets]
    directly to avoid double work.

    NOTE: locks the inner `data` for reading.
    */
    pub fn get_rtt_histogram(&self, bins: usize, n: usize) -> Vec<HistogramBucket> {
        let rtts: Vec<f64> = self.get_recent_rtts(n).iter().map(|&(_, s)| s).collect();
        make_histogram_buckets(rtts, bins)
    }

    /**
    Return the (estimated!) distance to this target in kilometers, based on the
    *all-time* minimum RTT. The windowed minimum would expire with eviction and
    let the estimate drift upwards; physical distance doesn't change, so the
    best sample ever seen is the right basis. A stats reset (`R`) starts the
    measurement over - the escape hatch for anycast / network moves.

    Returns an error if minimum RTT is not available.

    ### Formula:
    - `L_geodesic ​≈ (RTT_min ​− t0​) ⋅ v​ / (2 ⋅ s ⋅ factor)`

    where:
    - `L_geodesic` is the estimated one-way distance to the target (km)
    - `RTT_min` is the minimum observed round-trip time (s)
    - `t0` is a latency floor to account for non-propagation delays (s)
    - `v` is the speed of light in fiber (km/s)
    - `s` is a (default) stretch factor to account for non-direct paths, routing, etc.
    - `factor` is an additional user-defined stretch/compression factor
      (clamped to >0.1 to avoid div by zero)

    Further, we assume we can't go below the latency floor (`t0`) and the
    distance is at least 1 meter (0.001 km).

    NOTE: this is a very rough estimate and should not be relied upon.

    NOTE: locks the inner `data` for reading.
    */
    #[inline]
    pub fn est_distance_km(&self, factor: f64) -> Result<f64, String> {
        self.data.read().rtts.min_ever().map(|micros| {
            let rtt_min: f64 = (micros as f64 / 1e6).max(LATENCY_FLOOR); // assume at least t0
            let factor: f64 = factor.max(0.1); // avoid div by zero
            let l_geodesic: f64 =
                ((rtt_min - LATENCY_FLOOR) * SPEED_KM_S) / (2.0 * STRETCH_FACTOR * factor);
            l_geodesic.max(1e-3) // at least 1 meter
        })
    }

    /**
    String form of the (estimated!) distance to this target, derived from minimum RTT.

    ### Args:
    - `factor`: Stretch/compression factor (>0.0) to adjust distance estimates.

    NOTE: this is a very rough estimate and should be taken with a grain of salt.
    Many things can affect RTT that have nothing to do with physical distance,
    such as routing, congestion, peering, etc. Even though over the long term minimum
    RTT converges to smoot out most of the noise, it's not a reliable measure by any means.

    NOTE: locks the inner `data` for reading.
    */
    #[inline]
    pub fn est_distance_str(&self, factor: f64) -> String {
        match self.est_distance_km(factor) {
            Ok(dist) if dist > 0.0 => {
                match dist {
                    d if d < 2.0 => INFO_LOCAL.to_string(),
                    d if (2.0..30.0).contains(&d) => INFO_NEARBY.to_string(),
                    d if (30.0..BAND_SIZE_KM).contains(&d) => {
                        format!("< {:.0} km", BAND_SIZE_KM)
                    }
                    d if (BAND_SIZE_KM..BAND_SIZE_KM * 2.0).contains(&d) => {
                        format!("< {:.0} km", BAND_SIZE_KM * 2.0)
                    }
                    d if (BAND_SIZE_KM * 2.0..BAND_SIZE_KM * 5.0).contains(&d) => {
                        format!("< {:.0} km", BAND_SIZE_KM * 5.0)
                    }
                    d if (BAND_SIZE_KM * 5.0..BAND_SIZE_KM * 10.0).contains(&d) => {
                        format!("< {:.0} km", BAND_SIZE_KM * 10.0)
                    }
                    d if d > SPEED_KM_S / 5.0 => INFO_INTERPLANETARY.to_string(),
                    _ => {
                        // Quantize to nearest lower band
                        let banded = (dist / BAND_SIZE_KM).floor() * BAND_SIZE_KM;
                        format!("≈ {:.0}+ km", banded)
                    }
                }
            }
            _ => MISSING.to_string(),
        }
    }
}

impl fmt::Display for PingTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(name) = self.name() {
            write!(f, "{} ({})", self.addr, &*name)
        } else {
            write!(f, "{}", self.addr)
        }
    }
}

/* -------------------------------------------------------------------------- */

/// Record for a single sent/received packet.
#[derive(Debug, Clone)]
pub(crate) struct PacketRecord {
    pub seq: u16,
    pub sent: Instant,
    rtt: Option<Duration>,
}

impl PacketRecord {
    /// Create a new [PacketRecord] for a sent packet with the current timestamp.
    /// Receive timestamp must be set later when/if a response is received.
    pub fn new(seq: u16) -> Self {
        Self {
            seq,
            ..Default::default()
        }
    }

    /// Set [PacketRecord]'s RTT if it's already known. Intended for chaining with `new()`.
    pub fn with_rtt(mut self, rtt: Duration) -> Self {
        self.rtt = Some(rtt);
        self
    }

    /// Mark as "response received" as of the current timestamp.
    pub fn mark_received(&mut self) {
        self.rtt = Some(Instant::now().duration_since(self.sent));
    }

    /// Whether a response has been recorded for this packet.
    #[inline]
    pub fn has_response(&self) -> bool {
        self.rtt.is_some()
    }

    /// Return RTT if a response has been received.
    #[inline]
    pub fn rtt(&self) -> Result<Duration, String> {
        match self.rtt {
            Some(rtt) => Ok(rtt),
            None => Err(ERR_NO_RESP.into()),
        }
    }

    /// Set the RTT if known and/or `mark_received()` would introduce too much drift.
    pub fn set_rtt(&mut self, rtt: Duration) {
        self.rtt = Some(rtt);
    }
}

impl Default for PacketRecord {
    fn default() -> Self {
        Self {
            seq: 0,
            sent: Instant::now(),
            rtt: None,
        }
    }
}

/* ---------------------------------- */

/// Recent history of sent/received packets for a ping target.
#[derive(Debug, Clone)]
pub(crate) struct PacketHistory {
    records: Capped<PacketRecord>,
}

/// A history that keeps nothing: what [PingTargetInner]'s default holds until `new` sets the real one.
impl Default for PacketHistory {
    fn default() -> Self {
        Self::new(0)
    }
}

impl PacketHistory {
    /// Create a new [PacketHistory] with the specified capacity.
    pub fn new(capacity: usize) -> Self {
        Self { records: Capped::with_capacity(capacity) }
    }

    /// Add a new [PacketRecord] to the history, evicting the oldest if at capacity.
    pub fn push(&mut self, record: PacketRecord) {
        self.records.push(record);
    }

    /// Get the number of records in the history.
    #[inline]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Check if the history is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Clear all records from the history.
    pub fn clear(&mut self) {
        self.records.clear();
    }

    /// Get the oldest [PacketRecord], if any.
    #[inline]
    pub fn first(&self) -> Option<&PacketRecord> {
        self.records.front()
    }

    /// Get the most recent [PacketRecord], if any.
    #[inline]
    pub fn last(&self) -> Option<&PacketRecord> {
        self.records.back()
    }

    /// Get an iterator over the records.
    #[inline]
    pub fn iter(&self) -> std::collections::vec_deque::Iter<'_, PacketRecord> {
        self.records.iter()
    }

    /// Calculate the total timespan covered by the history.
    pub fn timespan(&self) -> Result<Duration, String> {
        if self.len() < 2 {
            return Err(ERR_NOTENOUGH.into());
        }
        let (first, last) = (self.first().unwrap().sent, self.last().unwrap().sent);
        Ok(last.duration_since(first))
    }

    /// Calculate packet loss as a float `[0.0 .. 1.0]`.
    pub fn loss(&self) -> f64 {
        if self.records.is_empty() {
            return 0.0;
        }

        let sent: f64 = self.records.len() as f64;
        let recv: f64 = self
            .iter()
            .filter(|rec: &&PacketRecord| rec.has_response())
            .count() as f64;
        (sent - recv) / sent
    }

    /// Count packets without response in the last N records
    pub fn recent_losses(&self, n: usize) -> usize {
        self.iter()
            .rev()
            .take(n)
            .filter(|r: &&PacketRecord| !r.has_response())
            .count()
    }

    /// Transitions between "responding" and "not responding" in last N records
    pub fn recent_transitions(&self, n: usize) -> usize {
        self.iter()
            .rev()
            .take(n)
            .map(|r| r.has_response())
            .tuple_windows()
            .filter(|(a, b)| a != b)
            .count()
    }

    #[inline]
    fn no_records_check(&self) -> Result<(), String> {
        if self.is_empty() {
            return Err(ERR_NORECORDS.into());
        }
        Ok(())
    }

    /// Determine the minimum RTT in the history.
    #[inline]
    pub fn min(&self) -> Result<Duration, String> {
        self.no_records_check()?;

        match self
            .iter()
            .filter_map(|rec: &PacketRecord| rec.rtt) // field, not rtt(): no Err String per loss
            .min()
        {
            Some(v) => Ok(v),
            None => Err(ERR_NO_RTT.into()),
        }
    }

    /// Determine the maximum RTT in the history.
    #[inline]
    pub fn max(&self) -> Result<Duration, String> {
        self.no_records_check()?;

        match self
            .iter()
            .filter_map(|rec: &PacketRecord| rec.rtt) // field, not rtt(): no Err String per loss
            .max()
        {
            Some(v) => Ok(v),
            None => Err(ERR_NO_RTT.into()),
        }
    }

    /// Calculate the mean (average) RTT in the history (or given N-sized window).
    pub fn mean(&self, n: Option<usize>) -> Result<Duration, String> {
        self.no_records_check()?;

        let skip: usize = match n {
            None => 0,
            Some(ws) if ws <= self.len() => self.len() - ws,
            Some(_) => return Err(ERR_LARGE_WIN.into()),
        };

        let (sum, count) = self
            .iter()
            .skip(skip)
            .filter_map(|rec| rec.rtt)
            .fold((Duration::ZERO, 0u32), |(s, c), rtt| (s + rtt, c + 1));

        if count == 0 {
            return Err(ERR_NOTENOUGH.into());
        }

        Ok(sum / count)
    }
}

/* ---------------------------------- */

// Implement conversions, iterators and indexing for PacketHistory
impl From<PacketHistory> for Vec<PacketRecord> {
    fn from(ph: PacketHistory) -> Vec<PacketRecord> {
        ph.into_iter().collect()
    }
}

impl<'a> From<&'a PacketHistory> for Vec<&'a PacketRecord> {
    fn from(ph: &'a PacketHistory) -> Vec<&'a PacketRecord> {
        ph.iter().collect()
    }
}

impl IntoIterator for PacketHistory {
    type Item = PacketRecord;
    type IntoIter = std::collections::vec_deque::IntoIter<PacketRecord>;

    fn into_iter(self) -> Self::IntoIter {
        self.records.into_iter()
    }
}

impl<'a> IntoIterator for &'a PacketHistory {
    type Item = &'a PacketRecord;
    type IntoIter = std::collections::vec_deque::Iter<'a, PacketRecord>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl Index<usize> for PacketHistory {
    type Output = PacketRecord;

    fn index(&self, index: usize) -> &Self::Output {
        &self.records[index]
    }
}

/* -------------------------------------------------------------------------- */

/// A single entry in a target's event timeline.
#[derive(Debug, Clone)]
pub(crate) enum EventKind {
    /// Outage confirmed after [OUTAGE_THRESH] consecutive misses.
    /// The event timestamp is backdated to the first missed probe.
    Down,
    /// Replies resumed; the outage lasted this long.
    Up(Duration),
    Paused,
    Resumed,
    Stopped,
    StatsReset,
    /// The reply TTL changed and stayed changed for [TTL_CONFIRM] replies:
    /// the path (or the far end's initial TTL) is different. IPv4 only.
    RouteChange { from: u8, to: u8 },
}

/// Outcome of feeding a reply TTL to [EventTracker::record_ttl].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TtlUpdate {
    /// Nothing to report: no TTL, unchanged, or a change not yet confirmed.
    None,
    /// First TTL seen in this epoch.
    First(u8),
    /// A confirmed change: (previous, new).
    Changed(u8, u8),
}

/// A timestamped target event for the per-target timeline.
#[derive(Debug, Clone)]
pub(crate) struct TargetEvent {
    pub when: TimeSinceEpoch,
    pub kind: EventKind,
}

impl TargetEvent {
    /// Render the event as a styled [Line] for the event popup.
    pub fn as_line(&self) -> Line<'static> {
        let ts = Span::raw(format!("{} ", self.when));
        let body: Span<'static> = match &self.kind {
            EventKind::Down => Span::raw(EVT_DOWN).light_red().bold(),
            EventKind::Up(dur) => {
                Span::raw(format!("{EVT_UP} {}", human_duration(*dur))).light_green()
            }
            EventKind::Paused => Span::raw(EVT_PAUSED).dim(),
            EventKind::Resumed => Span::raw(EVT_RESUMED).cyan(),
            EventKind::Stopped => Span::raw(EVT_STOPPED).dim().italic(),
            EventKind::StatsReset => Span::raw(EVT_RESET).dim(),
            EventKind::RouteChange { from, to } => Span::raw(format!(
                "{EVT_ROUTE} {from} -> {to} ({EVT_ROUTE_HOPS} {} -> {})",
                estimate_hops(*from),
                estimate_hops(*to)
            ))
            .yellow(),
        };
        Line::from_iter([ts, body])
    }
}

/* ---------------------------------- */

/**
Per-target outage accounting plus a bounded event timeline.

Lives inside [PingTargetInner], so all mutations happen under the
target's `data` write lock which [PingTarget::update_stats] (and the
pause/resume/stop paths) already hold.

### Outage semantics
- An *outage* starts after [OUTAGE_THRESH] consecutive missed probes and
  is backdated to the **send time of the first missed probe**. Shorter
  blips never become outages - per-packet loss already covers those.
- Any successful reply ends the outage; its duration is measured between
  probe *send* times (first missed -> first answered), so the configured
  timeout doesn't inflate it.
- Pausing or stopping a target closes an ongoing outage at that moment;
  paused/stopped time is excluded from the monitored time used for the
  availability estimate.
- Results arriving while paused/stopped, or for probes sent before the
  latest resume / stats reset (the `epoch`), are ignored: pings still in
  flight across a pause would otherwise open outages nobody is monitoring.
- A send refused by the OS (no route, network down) counts as a miss.

NOTE: in perf mode, ping results can complete out of order, so the
consecutive-miss counting (and thus outage edges) is approximate to
within the inflight window.
*/
#[derive(Debug)]
pub(crate) struct EventTracker {
    events: VecDeque<TargetEvent>,
    /// Send time of the first missed probe in the current loss run.
    miss_started: Option<Instant>,
    consec_misses: u32,
    in_outage: bool,
    /// Number of confirmed outages (including an ongoing one).
    outages: u32,
    /// Longest completed outage.
    longest: Duration,
    /// Total downtime over completed outages.
    total_down: Duration,
    /// When monitoring started (creation or last stats reset).
    started: Instant,
    /// Accumulated paused/stopped time (excluded from monitored time).
    paused_total: Duration,
    /// Set while paused or stopped.
    pause_since: Option<Instant>,
    /// Probes sent before this (creation, last resume or reset) are ignored.
    epoch: Instant,
    /// Last confirmed reply TTL (IPv4 only); survives pause/resume, not a reset.
    last_ttl: Option<u8>,
    /// A differing TTL and how many consecutive replies have carried it.
    ttl_candidate: Option<(u8, u32)>,
}

impl EventTracker {
    pub fn new(paused: bool) -> Self {
        let now: Instant = Instant::now();
        Self {
            events: VecDeque::with_capacity(16),
            miss_started: None,
            consec_misses: 0,
            in_outage: false,
            outages: 0,
            longest: Duration::ZERO,
            total_down: Duration::ZERO,
            started: now,
            paused_total: Duration::ZERO,
            pause_since: paused.then_some(now),
            epoch: now,
            last_ttl: None,
            ttl_candidate: None,
        }
    }

    /// Whether a result for the probe sent at `sent` should be accounted.
    #[inline]
    fn is_current(&self, sent: Instant) -> bool {
        self.pause_since.is_none() && sent >= self.epoch
    }

    /// Append an event with the current wall-clock timestamp.
    fn push(&mut self, kind: EventKind) {
        self.push_at(TimeSinceEpoch::new(), kind);
    }

    /// Append an event with an explicit (possibly backdated) timestamp.
    fn push_at(&mut self, when: TimeSinceEpoch, kind: EventKind) {
        if self.events.len() >= EVENT_CAP {
            self.events.pop_front();
        }
        self.events.push_back(TargetEvent { when, kind });
    }

    /// A reply was received for the probe sent at `sent`.
    pub fn record_success(&mut self, sent: Instant) {
        if !self.is_current(sent) {
            return;
        }
        if self.in_outage {
            self.close_outage(sent);
        }
        self.miss_started = None;
        self.consec_misses = 0;
    }

    /**
    The reply for the probe sent at `sent` carried this IP TTL, if known.

    A different TTL means the reply took a different path (or the far end
    changed its initial TTL). A new value must be seen on [TTL_CONFIRM]
    consecutive replies before a [EventKind::RouteChange] is recorded, so a
    single stray reply over another ECMP path doesn't make the timeline; a
    per-packet alternation between two paths never confirms at all.
    */
    pub fn record_ttl(&mut self, sent: Instant, ttl: Option<u8>) -> TtlUpdate {
        let Some(ttl) = ttl else {
            return TtlUpdate::None;
        };
        if !self.is_current(sent) {
            return TtlUpdate::None;
        }
        match self.last_ttl {
            None => {
                self.last_ttl = Some(ttl);
                TtlUpdate::First(ttl)
            }
            Some(cur) if cur == ttl => {
                self.ttl_candidate = None;
                TtlUpdate::None
            }
            Some(cur) => {
                let seen: u32 = match self.ttl_candidate {
                    Some((c, n)) if c == ttl => n + 1,
                    _ => 1,
                };
                if seen < TTL_CONFIRM {
                    self.ttl_candidate = Some((ttl, seen));
                    return TtlUpdate::None;
                }
                self.ttl_candidate = None;
                self.last_ttl = Some(ttl);
                self.push(EventKind::RouteChange { from: cur, to: ttl });
                TtlUpdate::Changed(cur, ttl)
            }
        }
    }

    /// The probe sent at `sent` timed out.
    pub fn record_miss(&mut self, sent: Instant) {
        if !self.is_current(sent) {
            return;
        }
        if self.miss_started.is_none() {
            self.miss_started = Some(sent);
        }
        self.consec_misses += 1;
        if !self.in_outage && self.consec_misses >= OUTAGE_THRESH {
            self.in_outage = true;
            self.outages += 1;
            // backdate the event to the first missed probe
            let ago: Duration = self.miss_started.map_or(Duration::ZERO, |t| t.elapsed());
            self.push_at(TimeSinceEpoch::new() - ago, EventKind::Down);
        }
    }

    /// Close an ongoing outage as of `end` and account its duration.
    fn close_outage(&mut self, end: Instant) {
        let dur: Duration = self
            .miss_started
            .map_or(Duration::ZERO, |t| end.saturating_duration_since(t));
        self.longest = self.longest.max(dur);
        self.total_down += dur;
        self.in_outage = false;
        self.miss_started = None;
        self.consec_misses = 0;
        self.push(EventKind::Up(dur));
    }

    /// Target was paused: close any ongoing outage, freeze monitored time.
    pub fn pause(&mut self) {
        if self.in_outage {
            self.close_outage(Instant::now());
        }
        self.miss_started = None;
        self.consec_misses = 0;
        if self.pause_since.is_none() {
            self.pause_since = Some(Instant::now());
        }
        self.push(EventKind::Paused);
    }

    /// Target was resumed: paused time goes to the excluded-time tally.
    pub fn resume(&mut self) {
        if let Some(p) = self.pause_since.take() {
            self.paused_total += p.elapsed();
        }
        self.epoch = Instant::now();
        self.push(EventKind::Resumed);
    }

    /// Target was permanently stopped. Accounted like an indefinite pause.
    pub fn stop(&mut self) {
        if self.in_outage {
            self.close_outage(Instant::now());
        }
        if self.pause_since.is_none() {
            self.pause_since = Some(Instant::now());
        }
        self.push(EventKind::Stopped);
    }

    /// Reset all accounting and the timeline (leaves a reset marker event).
    pub fn clear(&mut self, paused: bool) {
        let now: Instant = Instant::now();
        self.events.clear();
        self.miss_started = None;
        self.consec_misses = 0;
        self.in_outage = false;
        self.outages = 0;
        self.longest = Duration::ZERO;
        self.total_down = Duration::ZERO;
        self.started = now;
        self.paused_total = Duration::ZERO;
        self.pause_since = paused.then_some(now);
        self.epoch = now;
        self.last_ttl = None;
        self.ttl_candidate = None;
        self.push(EventKind::StatsReset);
    }

    /// Iterate over the recorded events, oldest first.
    pub fn events(&self) -> impl Iterator<Item = &TargetEvent> {
        self.events.iter()
    }

    /// Produce an [OutageSummary] snapshot for display.
    pub fn summary(&self) -> OutageSummary {
        let now: Instant = Instant::now();
        let current: Option<Duration> = match (self.in_outage, self.miss_started) {
            (true, Some(t)) => Some(now.saturating_duration_since(t)),
            _ => None,
        };
        let paused: Duration = self.paused_total
            + self
                .pause_since
                .map_or(Duration::ZERO, |p| now.saturating_duration_since(p));
        let monitored: Duration = now
            .saturating_duration_since(self.started)
            .saturating_sub(paused);
        let down: Duration = self.total_down + current.unwrap_or(Duration::ZERO);

        // require a minimal observation period before estimating availability
        let availability: Option<f64> = (monitored > Duration::from_millis(500))
            .then(|| (1.0 - down.as_secs_f64() / monitored.as_secs_f64()).clamp(0.0, 1.0));

        OutageSummary {
            outages: self.outages,
            longest: self.longest,
            total_down: down,
            current,
            availability,
        }
    }
}

impl Default for EventTracker {
    fn default() -> Self {
        Self::new(false)
    }
}

/* -------------------------------------------------------------------------- */

/// Where a target's traceroute run stands.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum TraceStatus {
    #[default]
    None,
    Running,
    Done(TraceEnd),
    Error(String),
}

/// A traceroute hop plus its asynchronously resolved PTR name and origin AS.
#[derive(Debug, Clone)]
pub(crate) struct TraceHopInfo {
    pub hop: TraceHop,
    pub name: QueryResponse,
    pub asinfo: QueryResponse,
}

impl TraceHopInfo {
    /// The PTR name for display: `...` while pending, `-` when there is none.
    fn name_str(&self) -> &str {
        match &self.name {
            QueryResponse::Text(s) => s,
            QueryResponse::None => TRACE_PENDING,
            _ => "-",
        }
    }
}

/// A target's latest traceroute: the hops found so far and how the run stands.
#[derive(Debug, Clone, Default)]
pub(crate) struct TraceState {
    pub hops: Vec<TraceHopInfo>,
    pub status: TraceStatus,
    pub started: Option<TimeSinceEpoch>,
}

/* ---------------------------------- */

/// Display-oriented snapshot of a target's outage accounting.
#[derive(Debug)]
pub(crate) struct OutageSummary {
    pub outages: u32,
    /// Longest completed outage.
    pub longest: Duration,
    /// Total downtime, including an ongoing outage.
    pub total_down: Duration,
    /// Duration of the ongoing outage, if any.
    pub current: Option<Duration>,
    /// Time-based availability estimate `[0.0 .. 1.0]` over the monitored
    /// (non-paused) period. `None` until enough time has been observed.
    pub availability: Option<f64>,
}

impl OutageSummary {
    /// Outage counts as a compact display string.
    pub fn counts_str(&self) -> String {
        match (self.outages, self.current) {
            (0, _) => "0".to_string(),
            (n, Some(cur)) => format!("{n} - DOWN for {}!", human_duration(cur)),
            (n, None) => format!(
                "{n} (max {}, sum {})",
                human_duration(self.longest),
                human_duration(self.total_down)
            ),
        }
    }

    /// Availability percentage as a display string.
    pub fn availability_str(&self) -> String {
        match self.availability {
            Some(a) => format!("{:.3}%", a * 1e2),
            None => MISSING.to_string(),
        }
    }
}

/* -------------------------------------------------------------------------- */

/// Snapshot of recent detailed packet history statistics.
#[derive(Debug)]
pub(crate) struct HistorySnapshot {
    /// Starting sequence number from historical data
    pub start_seq: u16,
    /// Ending sequence number from historical data
    pub end_seq: u16,
    pub gaps_in_seqs: bool,
    pub last_out_of_order: bool,
    pub recent_losses: usize,
    pub loss_pct: f64,
    pub min: Option<Duration>,
    pub max: Option<Duration>,
    pub mean: Option<Duration>,
}

impl HistorySnapshot {
    /// Extract recent history statistics from [PacketHistory].
    fn new_from(data: &PacketHistory) -> Self {
        let gaps_in_seqs: bool = {
            let mut expected_seq: Option<u16> = None;
            let mut gaps: bool = false;
            for rec in data.iter().rev().take(DEFAULT_WIN) {
                if let Some(exp) = expected_seq
                    && rec.seq.wrapping_add(1) != exp
                {
                    gaps = true;
                    break;
                }
                expected_seq = Some(rec.seq);
            }
            gaps
        };

        let last_out_of_order: bool = if data.len() >= 2 {
            let last: u16 = data.last().unwrap().seq;
            let second_last: u16 = data.iter().rev().nth(1).unwrap().seq;
            let delta: u16 = last.wrapping_sub(second_last);
            /*
            If delta > 32768, it wrapped the "wrong way" -> out of order.
            I'm told this is the "standard" way to check for u16 wraparound
            in sequence numbers, so let's go with it.
            */
            delta > 32768
        } else {
            false
        };

        Self {
            start_seq: match data.first() {
                Some(pr) => pr.seq,
                None => 0,
            },
            end_seq: match data.last() {
                Some(pr) => pr.seq,
                None => 0,
            },

            gaps_in_seqs,
            last_out_of_order,
            recent_losses: data.recent_losses(DEFAULT_WIN),
            loss_pct: data.loss(),

            min: data.min().ok(),
            max: data.max().ok(),
            mean: data.mean(None).ok(),
        }
    }
}

/* -------------------------------------------------------------------------- */

/**
Packet loss as a float `[0.0 .. 1.0]`, shared by the Loss column and its
sort key so the two always agree.

Probes still in flight are not losses: while the latest probe is within its
timeout (`latest_inflight`) only timed-out ones (`lost`) count. Past that
nothing can still be in flight, so every probe without a reply counts.
*/
pub(crate) fn loss_fraction(sent: u64, recv: u64, lost: u64, latest_inflight: bool) -> f64 {
    if sent == 0 {
        return 0.0;
    }
    let lost: u64 = if latest_inflight {
        lost
    } else {
        // Saturating: a stats reset racing an in-flight reply can leave recv > sent.
        sent.saturating_sub(recv).max(lost)
    };
    lost.min(sent) as f64 / sent as f64
}

/**
Snapshot of ping statistics at a point in time.

Includes stringifying methods for display purposes.
Unless otherwise noted, RTT values are stored as
microseconds and displayed as milliseconds.
*/
#[derive(Debug)]
pub(crate) struct StatsSnapshot {
    pub sent: u64,
    pub recv: u64,
    /// Probes that timed out (`sent - recv - lost` are still in flight).
    pub lost: u64,
    pub min: Option<u32>,
    pub max: Option<u32>,
    pub mean: Option<f64>,
    pub last: Option<u32>,
    pub stdev: Option<f64>,
    /// Current effective status of the target, `Stopped` / `Paused` layered on top
    /// as in [PingTarget::effective_status].
    pub status: PingStatus,
    /// History of recent sent/received packets. Only built by
    /// [StatsSnapshot::new_from_detailed] - it's ~6 passes over the history.
    pub hist: Option<HistorySnapshot>,
    /// Timestamp of this snapshot.
    pub when: Instant,
    /// The latest sequence number from master data AT THE TIME OF THIS SNAPSHOT
    pub latest_seq: u16,
    /// The instant when the latest packet (latest_seq) was sent
    pub latest_sent: Instant,
    timeout: Duration,
}

impl StatsSnapshot {
    /**
    Extract a [StatsSnapshot] from [PingTargetInner]

    - `timeout` is the overall ping timeout duration.
    */
    pub fn new_from(tgt: &Arc<PingTarget>, timeout: Duration) -> Self {
        Self::build(tgt, timeout, false)
    }

    /// Like [Self::new_from], but also fills in the [HistorySnapshot].
    pub fn new_from_detailed(tgt: &Arc<PingTarget>, timeout: Duration) -> Self {
        Self::build(tgt, timeout, true)
    }

    fn build(tgt: &Arc<PingTarget>, timeout: Duration, detailed: bool) -> Self {
        let data = tgt.data.read();
        let now: Instant = Instant::now();
        let (mean, min, max) = match data.rtts.mean_min_max() {
            Ok((mean, mi, ma)) => (Some(mean), Some(mi), Some(ma)),
            Err(_) => (None, None, None),
        };
        // the outer flags are atomics: [PingTarget::effective_status] would re-take `data`
        let status: PingStatus = if tgt.is_stopped() {
            PingStatus::Stopped
        } else if tgt.is_paused() {
            PingStatus::Paused
        } else {
            data.effective_status()
        };
        Self {
            when: now,
            sent: data.sent,
            recv: data.recv,
            lost: data.lost,
            mean,
            min,
            max,
            last: data.rtts.last().ok(),
            stdev: data.rtts.stdev().ok(),
            status,
            hist: detailed.then(|| HistorySnapshot::new_from(&data.recent)),
            latest_seq: data.last_seq,
            latest_sent: data.last_sent.unwrap_or(now),
            timeout,
        }
    }

    /**
    Packet loss percentage as a float `[0.0 .. 1.0]`.

    Probes still in flight are not losses: only timed-out ones count while
    the latest probe is within its timeout. Past that nothing can still be
    in flight, so every probe without a reply counts.
    */
    pub fn loss(&self) -> f64 {
        loss_fraction(self.sent, self.recv, self.lost, self.is_latest_inflight())
    }

    /**
    Whether the latest sent packet is still considered "in flight" (not yet timed out).

    NOTE: This is based on this snapshot's creation timestamp (`now`), not the current
    time, so it may be slightly out of date. Sufficient for display purposes.
    */
    #[inline]
    fn is_latest_inflight(&self) -> bool {
        self.timeout > self.when.duration_since(self.latest_sent)
    }

    /// Packet loss as formatted string. In-flight probes are masked, see [Self::loss].
    #[inline]
    pub fn loss_str(&self) -> String {
        if self.sent == 0 {
            MISSING.to_string()
        } else {
            format!("{:.1}%", 1e2 * self.loss())
        }
    }

    /// Minimum RTT as formatted string (as milliseconds).
    #[inline]
    pub fn min_str(&self) -> String {
        match self.min {
            Some(v) => format!("{:.2}", v as f64 / MICROS_PER_MILLI),
            None => MISSING.to_string(),
        }
    }

    /// Maximum RTT as formatted string (as milliseconds).
    #[inline]
    pub fn max_str(&self) -> String {
        match self.max {
            Some(v) => format!("{:.2}", v as f64 / MICROS_PER_MILLI),
            None => MISSING.to_string(),
        }
    }

    /// Last RTT as formatted string (as milliseconds).
    #[inline]
    pub fn last_str(&self) -> String {
        match self.last {
            Some(v) => format!("{:.2}", v as f64 / MICROS_PER_MILLI),
            None => MISSING.to_string(),
        }
    }

    /// Mean RTT as formatted string (as milliseconds).
    #[inline]
    pub fn mean_str(&self) -> String {
        match self.mean {
            Some(v) => format!("{:.2}", v / MICROS_PER_MILLI),
            None => MISSING.to_string(),
        }
    }

    /// Standard deviation as formatted string (as milliseconds).
    #[inline]
    pub fn stdev_str(&self) -> String {
        match self.stdev {
            Some(v) => format!("{:.2}", v / MICROS_PER_MILLI),
            None => MISSING.to_string(),
        }
    }
}

#[cfg(test)]
mod tracker_tests {
    use super::*;

    #[test]
    fn route_change_needs_confirmation() {
        let mut t = EventTracker::new(false);
        let start: Instant = Instant::now();
        let is_route = |e: &TargetEvent| matches!(e.kind, EventKind::RouteChange { .. });

        assert_eq!(t.record_ttl(start, None), TtlUpdate::None);
        assert_eq!(t.record_ttl(start, Some(57)), TtlUpdate::First(57));
        assert_eq!(t.record_ttl(start, Some(57)), TtlUpdate::None);

        // one stray reply over another path is not a route change yet
        assert_eq!(t.record_ttl(start, Some(55)), TtlUpdate::None);
        assert!(!t.events().any(is_route));
        // the second consecutive one confirms it
        assert_eq!(t.record_ttl(start, Some(55)), TtlUpdate::Changed(57, 55));
        assert!(matches!(
            t.events().last().unwrap().kind,
            EventKind::RouteChange { from: 57, to: 55 }
        ));

        // per-packet ECMP alternation never confirms
        for _ in 0..10 {
            assert_eq!(t.record_ttl(start, Some(57)), TtlUpdate::None);
            assert_eq!(t.record_ttl(start, Some(55)), TtlUpdate::None);
        }
        assert_eq!(t.events().filter(|e| is_route(e)).count(), 1);

        // paused: ignored entirely
        t.pause();
        assert_eq!(t.record_ttl(start, Some(60)), TtlUpdate::None);
        t.resume();
        // the last TTL survives a pause, so a path change while paused is reported
        let after: Instant = Instant::now();
        assert_eq!(t.record_ttl(after, Some(60)), TtlUpdate::None);
        assert_eq!(t.record_ttl(after, Some(60)), TtlUpdate::Changed(55, 60));

        // a stats reset forgets the TTL: the next reply seeds again, no event
        t.clear(false);
        assert_eq!(t.record_ttl(Instant::now(), Some(61)), TtlUpdate::First(61));
        assert!(!t.events().any(is_route));
    }

    #[test]
    fn outage_lifecycle() {
        let mut t = EventTracker::new(false);
        let start: Instant = Instant::now();

        // two misses: below threshold, no outage yet
        t.record_miss(start);
        t.record_miss(start + Duration::from_secs(1));
        assert_eq!(t.summary().outages, 0);
        assert!(t.summary().current.is_none());

        // third miss confirms the outage, backdated to the first miss
        t.record_miss(start + Duration::from_secs(2));
        let s = t.summary();
        assert_eq!(s.outages, 1);
        assert!(s.current.is_some(), "outage should be ongoing");
        assert!(matches!(t.events().last().unwrap().kind, EventKind::Down));

        // a reply ends it; duration = first missed send -> answered send
        t.record_success(start + Duration::from_secs(5));
        let s = t.summary();
        assert_eq!(s.outages, 1);
        assert!(s.current.is_none());
        assert_eq!(s.longest, Duration::from_secs(5));
        assert!(matches!(
            t.events().last().unwrap().kind,
            EventKind::Up(d) if d == Duration::from_secs(5)
        ));

        // a single new miss is not an outage
        t.record_miss(start + Duration::from_secs(6));
        assert_eq!(t.summary().outages, 1);
    }

    #[test]
    fn pause_closes_outage_and_reset_clears() {
        let mut t = EventTracker::new(false);
        let start: Instant = Instant::now();
        for i in 0..3 {
            t.record_miss(start + Duration::from_secs(i));
        }
        assert_eq!(t.summary().outages, 1);

        t.pause();
        let s = t.summary();
        assert!(s.current.is_none(), "pause should close the outage");
        assert_eq!(s.outages, 1);
        assert!(matches!(t.events().last().unwrap().kind, EventKind::Paused));

        t.resume();
        assert!(matches!(
            t.events().last().unwrap().kind,
            EventKind::Resumed
        ));

        t.clear(false);
        let s = t.summary();
        assert_eq!((s.outages, s.total_down), (0, Duration::ZERO));
        // the reset marker is the only remaining event
        assert_eq!(t.events().count(), 1);
        assert!(matches!(
            t.events().last().unwrap().kind,
            EventKind::StatsReset
        ));
    }

    #[test]
    fn stale_results_are_ignored() {
        let mut t = EventTracker::new(false);
        let before_pause: Instant = Instant::now();

        // misses from probes still in flight when paused must not open an outage
        t.pause();
        for _ in 0..5 {
            t.record_miss(before_pause);
        }
        assert_eq!(t.summary().outages, 0, "paused: results ignored");

        // ...nor after resume, as they were sent before it
        t.resume();
        for _ in 0..5 {
            t.record_miss(before_pause);
        }
        assert_eq!(t.summary().outages, 0, "pre-resume probes ignored");

        // fresh probes count again
        let now: Instant = Instant::now();
        for i in 0..3 {
            t.record_miss(now + Duration::from_millis(i));
        }
        assert_eq!(t.summary().outages, 1);
    }
}

#[cfg(test)]
mod target_tests {
    use super::*;
    use futures::executor::block_on;
    use std::{io, net::Ipv4Addr, thread};
    use surge_ping::PingSequence;

    #[test]
    fn trace_state_lifecycle_and_lines() {
        let tgt = PingTarget::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 60, 10, false);
        assert_eq!(tgt.trace().status, TraceStatus::None);
        let lines = tgt.trace_lines();
        assert_eq!(lines.len(), 2, "title + blank, no start time: {lines:?}");

        assert!(tgt.trace_begin());
        assert!(!tgt.trace_begin(), "already running");
        assert_eq!(tgt.trace().status, TraceStatus::Running);

        let router = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        tgt.trace_push(TraceHop {
            ttl: 1,
            addr: Some(router),
            rtt: Some(Duration::from_micros(412)),
            kind: HopKind::Router,
        });
        tgt.trace_push(TraceHop {
            ttl: 2,
            addr: None,
            rtt: None,
            kind: HopKind::Silent,
        });
        tgt.trace_push(TraceHop {
            ttl: 3,
            addr: Some(tgt.addr),
            rtt: Some(Duration::from_millis(12)),
            kind: HopKind::Target,
        });
        tgt.trace_annotate(1, QueryResponse::Text("gw.lan".into()), QueryResponse::Empty);
        tgt.trace_annotate(9, QueryResponse::Text("nope".into()), QueryResponse::Empty);
        tgt.trace_finish(Ok(TraceEnd::Reached));

        let t = tgt.trace();
        assert_eq!(t.status, TraceStatus::Done(TraceEnd::Reached));
        assert_eq!(t.hops.len(), 3);
        assert_eq!(t.hops[0].name_str(), "gw.lan");
        assert_eq!(t.hops[2].name_str(), TRACE_PENDING, "not annotated yet");

        let text: Vec<String> = tgt.trace_lines().iter().map(|l| l.to_string()).collect();
        assert_eq!(text.len(), 3 + 3, "title, started, blank, three hops: {text:?}");
        assert!(text[0].contains(TRACE_REACHED), "{}", text[0]);
        assert!(text[3].contains("0.412 ms") && text[3].contains("gw.lan"), "{}", text[3]);
        assert_eq!(text[4].trim(), "2  *");
        assert!(text[5].contains("8.8.8.8") && text[5].ends_with(TRACE_PENDING), "{}", text[5]);

        // a new run discards the old one
        assert!(tgt.trace_begin());
        assert!(tgt.trace().hops.is_empty());
    }

    #[test]
    fn trace_lines_truncate_non_ascii_names() {
        let tgt = PingTarget::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 60, 10, false);
        assert!(tgt.trace_begin());
        for ttl in 1..=2 {
            tgt.trace_push(TraceHop {
                ttl,
                addr: Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, ttl))),
                rtt: Some(Duration::from_millis(1)),
                kind: HopKind::Router,
            });
        }
        // a multi-byte char straddles byte TRACE_NAME_MAX: byte truncation would panic
        let long: String = format!("{}ü.example", "a".repeat(TRACE_NAME_MAX - 1));
        tgt.trace_annotate(1, QueryResponse::Text(long), QueryResponse::Empty);
        tgt.trace_annotate(2, QueryResponse::Text("ä.lan".into()), QueryResponse::Empty);

        let text: Vec<String> = tgt.trace_lines().iter().map(|l| l.to_string()).collect();
        let want: String = format!("{}ü", "a".repeat(TRACE_NAME_MAX - 1));
        assert!(text[3].contains(&want), "{}", text[3]);
        assert!(!text[3].contains(".example"), "{}", text[3]);
        // the AS column starts at the same char offset on both lines
        let as_col = |s: &str| s.chars().count() - 1; // both end in the one-char "-"
        assert_eq!(as_col(&text[3]), as_col(&text[4]), "{text:?}");

        let mut s: String = "äöü".into();
        truncate_chars(&mut s, 2);
        assert_eq!(s, "äö");
        truncate_chars(&mut s, 5);
        assert_eq!(s, "äö");
    }

    #[test]
    fn stale_results_keep_paused_and_stopped_status() {
        let seq = PingSequence(0);
        let timeout = || SurgeError::Timeout { seq };
        let wait: Duration = Duration::from_secs(2);
        let status = |t: &Arc<PingTarget>| StatsSnapshot::new_from(t, wait).status;

        // a target that never answers, past the unreachable threshold
        let addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let tgt = Arc::new(PingTarget::new(addr, 60, 100, false));
        for seq in 0..=DEFAULT_WIN as u16 {
            tgt.data.write().sent += 1;
            block_on(tgt.update_stats(Err(timeout()), PacketRecord::new(seq)));
        }
        assert!(tgt.is_unreachable());
        assert_eq!(status(&tgt), PingStatus::NotReachable);

        // a probe in flight across the pause times out afterwards
        let inflight: PacketRecord = PacketRecord::new(99);
        tgt.pause();
        tgt.data.write().sent += 1;
        block_on(tgt.update_stats(Err(timeout()), inflight.clone()));
        assert_eq!(tgt.data.read().raw_status, PingStatus::Paused);
        assert_eq!(status(&tgt), PingStatus::Paused);
        assert!(!tgt.is_unreachable(), "paused: not removable");
        assert!(!tgt.data.read().is_unreachable());

        // ...or after the resume: still not allowed to clobber `Resuming`
        tgt.resume();
        block_on(tgt.update_stats(Err(timeout()), inflight.clone()));
        assert_eq!(tgt.data.read().raw_status, PingStatus::Resuming);

        // fresh probes drive the status again
        thread::sleep(Duration::from_millis(1));
        block_on(tgt.update_stats(Err(timeout()), PacketRecord::new(100)));
        assert_eq!(tgt.data.read().raw_status, PingStatus::Timeout);

        // stopped: a late result neither changes the status nor its display
        let inflight: PacketRecord = PacketRecord::new(101);
        tgt.stop();
        block_on(tgt.update_stats(Err(timeout()), inflight));
        assert_eq!(tgt.data.read().raw_status, PingStatus::Stopped);
        assert_eq!(status(&tgt), PingStatus::Stopped);
        assert!(!tgt.is_unreachable());
    }

    #[test]
    fn loss_masks_only_in_flight_probes() {
        let addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let tgt = Arc::new(PingTarget::new(addr, 60, 10, false));
        let wait: Duration = Duration::from_secs(2);
        let set = |sent: u64, recv: u64, lost: u64, ago: Duration| {
            let mut d = tgt.data.write();
            (d.sent, d.recv, d.lost) = (sent, recv, lost);
            d.last_sent = Some(Instant::now() - ago);
        };
        let loss = || StatsSnapshot::new_from(&tgt, wait).loss_str();

        assert_eq!(loss(), MISSING);
        // one genuine loss long ago, the latest probe just sent
        set(1000, 999, 1, Duration::ZERO);
        assert_eq!(loss(), "0.1%");
        // the missing reply is just in flight
        set(1000, 999, 0, Duration::ZERO);
        assert_eq!(loss(), "0.0%");
        // perf mode: several in flight at once are all masked
        set(1000, 997, 1, Duration::ZERO);
        assert_eq!(loss(), "0.1%");
        // past the timeout nothing is in flight: unanswered means lost
        set(1000, 997, 1, wait * 2);
        assert_eq!(loss(), "0.3%");

        // a timeout result counts as lost, a reset clears it
        tgt.data.write().sent += 1;
        let seq = PingSequence(0);
        block_on(tgt.update_stats(Err(SurgeError::Timeout { seq }), PacketRecord::new(0)));
        assert_eq!(tgt.data.read().lost, 2);
        tgt.reset_stats();
        assert_eq!(tgt.data.read().lost, 0);
    }

    #[test]
    fn results_from_before_reset_are_dropped() {
        let tgt = PingTarget::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 60, 10, false);
        let old: PacketRecord = PacketRecord::new(0); // probe in flight...
        thread::sleep(Duration::from_millis(1));
        tgt.reset_stats(); // ...across a reset
        tgt.data.write().sent = 1; // a fresh post-reset probe in flight

        // a late send error must not undo the fresh probe's `sent`
        let err = SurgeError::IOError(io::Error::other("no route"));
        block_on(tgt.update_stats(Err(err), old.clone()));
        // a late timeout must not count as a loss or an outage miss
        let timeout = SurgeError::Timeout { seq: PingSequence(0) };
        block_on(tgt.update_stats(Err(timeout), old));

        let data = tgt.data.read();
        assert_eq!(data.sent, 1);
        assert!(data.recent.is_empty(), "stale results must not enter the history");
        assert_eq!(data.raw_status, PingStatus::None);

        // post-reset probes are accounted as usual
        drop(data);
        let new: PacketRecord = PacketRecord::new(1);
        let timeout = SurgeError::Timeout { seq: PingSequence(1) };
        block_on(tgt.update_stats(Err(timeout), new));
        assert_eq!(tgt.data.read().recent.len(), 1);
    }
}
