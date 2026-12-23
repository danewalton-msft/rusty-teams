//! Linux and macOS with a Chromium browser: parks the hidden Teams tab on a static page of
//! its own origin, like the WebView2 host does on Windows. The running Teams web app holds
//! close to a gigabyte; the parked page keeps the MSAL cache reachable for token refreshes at
//! a fraction of that. The session wakes the tab when it needs the running app again
//! (`Transport::wake`), and this parks it once more.
//!
//! The quiet period counts from the last time the session opened or woke the tab, not from
//! the last command: commands go over a connection the session keeps, which this transport
//! does not see. Windows counts commands in flight (`webview::park`); here a page-run call
//! that overlaps the navigation loses its page connection (a read retries, a write fails).
//!
//! A tab on the MCAS proxy is never parked: a session policy that blocks downloads turns the
//! park page into a blocked file download in the user's Downloads, and the tab stays on Teams.
//! A tab on another Teams host is not parked either: the park page would leave its MSAL cache
//! on the other origin. Every park attempt starts a new quiet period. A park that does not land
//! on the park page within `PARK_SETTLE` counts as a failure, and after `MAX_PARK_FAILURES`
//! without a park that landed in between, parking stops for the rest of the session. A wake or
//! call during the attempt, a tab list we cannot read, a tab that went away, or a lost
//! connection to the browser does not count, and does not reset the count either.
//!
//! With `--endpoint` the app does not run the browser, so it parks only with `--park-tab`
//! ([`endpoint_transport`]): that browser may be one the user looks at. There it also leaves a
//! Teams tab alone while its window has the focus.

use std::future::Future;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use session::Transport as _;

const PARK_DELAY: Duration = Duration::from_secs(60);
const PARK_POLL: Duration = Duration::from_secs(15);
/// Same idle window as Windows WebView2 (`webview::sleep::SLEEP_AFTER`).
pub(crate) const SLEEP_AFTER: Duration = Duration::from_secs(180);
/// How long the navigation to the park page may take before it counts as not landed.
const PARK_SETTLE: Duration = Duration::from_secs(10);
const PARK_CHECK: Duration = Duration::from_secs(1);
/// How long the cache check in a `--endpoint` browser's Teams tab may take.
const ENDPOINT_PROBE: Duration = Duration::from_secs(5);

/// How long and how often `landed` looks at the tab, small in tests.
#[derive(Clone, Copy)]
struct Wait {
    settle: Duration,
    check: Duration,
}

const PARK_WAIT: Wait = Wait {
    settle: PARK_SETTLE,
    check: PARK_CHECK,
};
const MAX_PARK_FAILURES: usize = 3;

/// When the session last opened or woke the tab, and who needs it to stay loaded.
pub struct ParkClock {
    holds: AtomicUsize,
    failures: AtomicUsize,
    // goes up on every open, wake and park attempt, so a wake in between is seen
    uses: AtomicU64,
    last_use: Mutex<Instant>,
    /// Last open or wake. Park attempts do not reset this, so sleep can follow 180 s after the last call.
    last_open: Mutex<Instant>,
}

impl ParkClock {
    pub fn new() -> Arc<Self> {
        Arc::new(ParkClock {
            holds: AtomicUsize::new(0),
            failures: AtomicUsize::new(0),
            uses: AtomicU64::new(0),
            last_use: Mutex::new(Instant::now()),
            last_open: Mutex::new(Instant::now()),
        })
    }

    /// The tab was just opened or woken: leave it running for the quiet period.
    pub fn touch(&self) {
        let _ = self.mark_use();
        if let Ok(mut last_open) = self.last_open.lock() {
            *last_open = Instant::now();
        }
    }

    /// Also call before a park, so the next try waits a full quiet period. Returns the new use
    /// count, taken in one step so a wake right after it is still seen.
    fn mark_use(&self) -> u64 {
        let uses = self.uses.fetch_add(1, Ordering::SeqCst) + 1;
        if let Ok(mut last_use) = self.last_use.lock() {
            *last_use = Instant::now();
        }
        uses
    }

    /// A call holds the tab: a navigation would cut its page sockets.
    pub fn hold(&self, held: bool) {
        if held {
            self.holds.fetch_add(1, Ordering::SeqCst);
        } else {
            let _ = self
                .holds
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |holds| {
                    Some(holds.saturating_sub(1))
                });
        }
    }

    /// Nothing claimed the tab since `attempt`: no wake, no open and no call holding it.
    fn may_navigate(&self, attempt: u64) -> bool {
        !self.used_since(attempt) && self.holds.load(Ordering::SeqCst) == 0
    }

    /// True when the session opened or woke the tab after `attempt`.
    fn used_since(&self, attempt: u64) -> bool {
        self.uses.load(Ordering::SeqCst) != attempt
    }

    /// Counts parks that did not land. False once parking should stop for this session.
    /// An inconclusive attempt is not passed here, so it neither adds to nor clears the count.
    fn keep_parking_after(&self, landed: bool) -> bool {
        if landed {
            self.failures.store(0, Ordering::SeqCst);
            return true;
        }
        self.failures.fetch_add(1, Ordering::SeqCst) + 1 < MAX_PARK_FAILURES
    }

    fn given_up(&self) -> bool {
        self.failures.load(Ordering::SeqCst) >= MAX_PARK_FAILURES
    }

    fn due(&self, now: Instant) -> bool {
        self.holds.load(Ordering::SeqCst) == 0
            && self
                .last_use
                .lock()
                .is_ok_and(|last_use| now.duration_since(*last_use) >= PARK_DELAY)
    }

    /// Idle long enough to stop the browser. Counts from the last open or wake, not from a park.
    pub(crate) fn sleep_due(&self, now: Instant) -> bool {
        self.holds.load(Ordering::SeqCst) == 0
            && self
                .last_open
                .lock()
                .is_ok_and(|last_open| now.duration_since(*last_open) >= SLEEP_AFTER)
    }

    fn held(&self) -> bool {
        self.holds.load(Ordering::SeqCst) > 0
    }
}

/// The browser that holds the Teams tab, as the park loop sees it.
pub trait ParkHost: Send + Sync + 'static {
    /// The browser's tabs, `None` when the list could not be read.
    fn read_tabs(&self) -> impl Future<Output = Option<Vec<browser::Tab>>> + Send;

    /// The tab must stay as it is for now, however long the session left it alone.
    fn keep_loaded(&self) -> bool;

    /// True when Teams runs in the tab and signed in: not parked, not a login page.
    fn ready_to_park(&self) -> impl Future<Output = bool> + Send;
}

impl ParkHost for browser::Browser {
    async fn read_tabs(&self) -> Option<Vec<browser::Tab>> {
        self.tabs().await.ok()
    }

    // the proxy can make the park page a blocked download, so dont park behind it
    fn keep_loaded(&self) -> bool {
        self.is_asleep() || self.behind_mcas() || self.is_busy() || self.is_visible_managed()
    }

    // False for a parked tab, a login page and a Teams that has not signed in yet.
    async fn ready_to_park(&self) -> bool {
        self.teams_has_msal_cache().await
    }
}

/// A browser at `--endpoint` that the app does not run.
struct EndpointBrowser {
    endpoint: String,
    transport: Arc<session::CdpTransport>,
}

impl ParkHost for EndpointBrowser {
    async fn read_tabs(&self) -> Option<Vec<browser::Tab>> {
        let targets = session::list_targets(&self.endpoint).await.ok()?;
        Some(browser::tabs_from_targets(&targets))
    }

    fn keep_loaded(&self) -> bool {
        false
    }

    async fn ready_to_park(&self) -> bool {
        let Some(tabs) = self.read_tabs().await else {
            return false;
        };
        if teams_tab(&tabs).is_none_or(|tab| tab.parked) {
            return false;
        }
        let Ok(Some((control, _))) = self.transport.open(session::App::Teams, false).await else {
            return false;
        };
        // someone working in the tab keeps it, the park page would take it away from them
        let expression = format!(
            "!document.hasFocus() && {}",
            browser::TEAMS_MSAL_CACHE_EXPRESSION
        );
        matches!(
            control.evaluate_within(&expression, ENDPOINT_PROBE).await,
            Ok(Value::Bool(true))
        )
    }
}

/// The `--endpoint` transport with `--park-tab`: the session's opens, wakes and calls reach
/// the park clock, like the managed browser's transport.
struct ParkingTransport {
    inner: session::CdpTransport,
    park: Arc<ParkClock>,
}

impl session::Transport for ParkingTransport {
    fn check(&self) -> session::BoxFuture<'_, session::Result<()>> {
        self.inner.check()
    }

    fn open(
        &self,
        app: session::App,
        with_events: bool,
    ) -> session::BoxFuture<'_, session::Result<Option<session::OpenedTab>>> {
        Box::pin(async move {
            self.park.touch();
            self.inner.open(app, with_events).await
        })
    }

    fn wake(&self, app: session::App) -> session::BoxFuture<'_, session::Result<()>> {
        Box::pin(async move {
            self.park.touch();
            self.inner.wake(app).await
        })
    }

    fn diagnose(
        &self,
        apps: &'static [session::App],
    ) -> session::BoxFuture<'_, session::Result<session::Diagnosis>> {
        self.inner.diagnose(apps)
    }

    fn hold(&self, app: session::App, held: bool) {
        self.park.hold(held);
        self.inner.hold(app, held)
    }
}

/// The transport for a browser at `endpoint` that parks its Teams tab when the session leaves
/// it alone (`--park-tab`).
pub fn endpoint_transport(endpoint: &str) -> Arc<dyn session::Transport> {
    let endpoint = endpoint.trim_end_matches('/');
    let park = ParkClock::new();
    let transport = Arc::new(session::CdpTransport::new(endpoint));
    let host = EndpointBrowser {
        endpoint: endpoint.to_owned(),
        transport: transport.clone(),
    };
    log::info!("--park-tab: the Teams tab of the --endpoint browser parks when not in use");
    spawn(park.clone(), host, transport, || false);
    Arc::new(ParkingTransport {
        inner: session::CdpTransport::new(endpoint),
        park,
    })
}

pub fn spawn(
    clock: Arc<ParkClock>,
    host: impl ParkHost,
    transport: Arc<dyn session::Transport>,
    on_guest_tenant: impl Fn() -> bool + Send + 'static,
) {
    app_base::runtime::handle().spawn(async move {
        while !clock.given_up() {
            tokio::time::sleep(PARK_POLL).await;
            if !session_may_park(host.keep_loaded(), on_guest_tenant())
                || !clock.due(Instant::now())
            {
                continue;
            }
            if !host.ready_to_park().await || !clock.due(Instant::now()) {
                continue;
            }
            let attempt = clock.mark_use();
            let landed = match park(&host, transport.as_ref(), &clock, attempt).await {
                Attempt::Inconclusive => continue,
                Attempt::Landed => {
                    log::info!("Teams tab parked");
                    true
                }
                Attempt::Failed => {
                    log::debug!("the Teams tab did not reach the park page");
                    false
                }
            };
            if !clock.keep_parking_after(landed) {
                log::warn!(
                    "the Teams tab did not park {MAX_PARK_FAILURES} times, parking stops for this session"
                );
            }
        }
    });
}

/// The MCAS proxy can turn the park page into a blocked download. A guest sign-in moves the tab
/// onto that tenant, and a wake loads the plain start URL, which drops the tenantId.
/// A busy or visible managed browser also keeps its tab loaded.
fn session_may_park(keep_loaded: bool, on_guest_tenant: bool) -> bool {
    !keep_loaded && !on_guest_tenant
}

/// Why the managed browser stays up. Same idea as Windows `webview::sleep::blocker`.
pub(crate) fn sleep_blocker(
    personal: bool,
    visible: bool,
    held: bool,
    behind_mcas: bool,
    on_guest_tenant: bool,
    login_pending: bool,
    chromium_unparked: bool,
    busy: bool,
) -> Option<&'static str> {
    [
        (personal, "personal"),
        (visible, "sign-in window"),
        (held, "tab held"),
        (behind_mcas, "MCAS"),
        (on_guest_tenant, "guest tenant"),
        (login_pending, "sign-in pending"),
        (chromium_unparked, "tab is not parked"),
        (busy, "browser busy"),
    ]
    .into_iter()
    .find_map(|(blocked, reason)| blocked.then_some(reason))
}

pub fn spawn_sleep(
    clock: Arc<ParkClock>,
    browser: browser::Browser,
    personal: bool,
    on_guest_tenant: impl Fn() -> bool + Send + Sync + 'static,
) {
    app_base::runtime::handle().spawn(async move {
        loop {
            tokio::time::sleep(PARK_POLL).await;
            if browser.is_asleep() || !clock.sleep_due(Instant::now()) {
                continue;
            }
            let Ok(status) = browser.status().await else {
                continue;
            };
            if !status.running {
                continue;
            }
            let login_pending = status.login_state == browser::LoginState::Required;
            let chromium = browser.bidi().is_none();
            let parked = status
                .tabs
                .iter()
                .any(|tab| tab.app == Some(browser::App::Teams) && tab.parked);
            // Firefox never parks through the Chromium park loop, so the cache check happens here.
            // After sign-in and a token wake the tab sits on robots.txt; that page is still the
            // Teams origin, so the cache check must allow a parked tab.
            if !chromium && !browser.teams_has_msal_cache_on_parked_tab().await {
                continue;
            }
            if let Some(reason) = sleep_blocker(
                personal,
                browser.is_visible_managed(),
                clock.held(),
                browser.behind_mcas(),
                on_guest_tenant(),
                login_pending,
                chromium && !parked,
                browser.is_busy(),
            ) {
                log::debug!("managed browser stays awake, {reason}");
                continue;
            }
            if !clock.sleep_due(Instant::now()) {
                continue;
            }
            let clock_for_sleep = clock.clone();
            let guest_for_sleep = &on_guest_tenant;
            if let Err(error) = browser
                .fall_asleep_if_idle(|| {
                    clock_for_sleep.sleep_due(Instant::now())
                        && !clock_for_sleep.held()
                        && !guest_for_sleep()
                        && !personal
                })
                .await
            {
                log::warn!("managed browser did not sleep: {error}");
            }
        }
    });
}

/// What one park attempt says about the park page.
#[derive(Debug, PartialEq, Eq)]
enum Attempt {
    Landed,
    /// The tab stayed on Teams and did not reach the park page in time.
    Failed,
    /// Nothing to learn: no tab to park, a tab on MCAS, a browser we could not reach or lost,
    /// a tab that went away, or a wake or call during the attempt. Not a failure.
    Inconclusive,
}

async fn park(
    host: &impl ParkHost,
    transport: &dyn session::Transport,
    clock: &ParkClock,
    attempt: u64,
) -> Attempt {
    // look at the tab itself, the mcas flag of the browser can be behind
    let Some(tabs) = host.read_tabs().await else {
        return Attempt::Inconclusive;
    };
    if !should_park(&tabs) {
        return Attempt::Inconclusive;
    }
    let app = session::App::Teams;
    // a browser that restarts or a broken socket says nothing about the park page
    let Ok(Some((control, _))) = transport.open(app, false).await else {
        return Attempt::Inconclusive;
    };
    // the awaits above take time, a wake or a call in between must keep its tab
    if !clock.may_navigate(attempt) {
        return Attempt::Inconclusive;
    }
    let park_url = tabs
        .iter()
        .find(|tab| tab.app == Some(browser::App::Teams))
        .and_then(|tab| tab.host.as_deref())
        .map(|host| app.park_url_like(&format!("https://{host}/")))
        .unwrap_or_else(|| app.park_url(false));
    // the tab is not on the proxy, so the park page is the plain origin one. A blocked or
    // failed page load still answers Ok, an Err is a lost connection to the tab, which says
    // nothing about the park page.
    if let Err(error) = control
        .call("Page.navigate", json!({ "url": park_url }))
        .await
    {
        log::debug!("park navigation lost the tab: {error}");
        return Attempt::Inconclusive;
    }
    let read_tabs = || host.read_tabs();
    landed(read_tabs, clock, attempt, PARK_WAIT).await
}

/// Waits up to `wait.settle` for the tab to show up on the park page. `read_tabs` gives
/// `None` when the tab list could not be read.
async fn landed<F, Fut>(read_tabs: F, clock: &ParkClock, attempt: u64, wait: Wait) -> Attempt
where
    F: Fn() -> Fut,
    Fut: Future<Output = Option<Vec<browser::Tab>>>,
{
    let deadline = Instant::now() + wait.settle;
    let mut seen_unparked = false;
    while Instant::now() < deadline {
        tokio::time::sleep(wait.check).await;
        if clock.used_since(attempt) {
            return Attempt::Inconclusive;
        }
        match read_tabs().await {
            // the tab went away, also when we saw it on Teams before, that is no failed park
            Some(tabs) if teams_tab(&tabs).is_none() => return Attempt::Inconclusive,
            Some(tabs) if teams_tab(&tabs).is_some_and(|tab| tab.parked) => {
                return Attempt::Landed;
            }
            Some(_) => seen_unparked = true,
            None => {}
        }
    }
    if seen_unparked {
        Attempt::Failed
    } else {
        Attempt::Inconclusive
    }
}

fn teams_tab(tabs: &[browser::Tab]) -> Option<&browser::Tab> {
    tabs.iter().find(|tab| tab.app == Some(browser::App::Teams))
}

/// Parks only when every Teams tab is on the park page's own host, so off the MCAS proxy and
/// not on the other Teams host. The navigation picks its own Teams tab, so one tab elsewhere
/// is enough to leave them all alone.
fn should_park(tabs: &[browser::Tab]) -> bool {
    let mut teams = tabs
        .iter()
        .filter(|tab| tab.app == Some(browser::App::Teams))
        .peekable();
    teams.peek().is_some() && teams.all(|tab| tab.host.as_deref().is_some_and(on_park_host))
}

fn on_park_host(host: &str) -> bool {
    session::App::Teams
        .park_url(false)
        .strip_prefix("https://")
        .and_then(|rest| rest.strip_prefix(host))
        .is_some_and(|path| path.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clock_used(ago: Duration) -> Arc<ParkClock> {
        let clock = ParkClock::new();
        *clock.last_use.lock().unwrap() = Instant::now() - ago;
        *clock.last_open.lock().unwrap() = Instant::now() - ago;
        clock
    }

    #[test]
    fn a_tab_parks_only_after_the_quiet_period() {
        assert!(!clock_used(Duration::from_secs(5)).due(Instant::now()));
        assert!(clock_used(PARK_DELAY).due(Instant::now()));
    }

    #[test]
    fn a_wake_restarts_the_quiet_period() {
        let clock = clock_used(PARK_DELAY);
        clock.touch();
        assert!(!clock.due(Instant::now()));
    }

    #[test]
    fn a_held_tab_never_parks_and_releases_are_counted() {
        let clock = clock_used(PARK_DELAY);
        clock.hold(true);
        clock.hold(true);
        clock.hold(false);
        assert!(!clock.due(Instant::now()));
        clock.hold(false);
        assert!(clock.due(Instant::now()));
        clock.hold(false);
        assert!(clock.due(Instant::now()));
    }

    #[test]
    fn a_park_attempt_waits_a_full_quiet_period_before_the_next() {
        let clock = clock_used(PARK_DELAY);
        let _ = clock.mark_use();
        assert!(!clock.due(Instant::now()));
    }

    fn tab(host: Option<&str>) -> browser::Tab {
        browser::Tab {
            id: "t".into(),
            app: Some(browser::App::Teams),
            host: host.map(str::to_owned),
            login: false,
            parked: false,
            web: host.is_some(),
            secure: host.is_some(),
        }
    }

    #[test]
    fn a_tab_on_a_guest_tenant_or_behind_mcas_never_parks() {
        assert!(session_may_park(false, false));
        assert!(!session_may_park(false, true));
        assert!(!session_may_park(true, false));
    }

    #[test]
    fn a_tab_on_the_mcas_proxy_is_not_parked() {
        assert!(!should_park(&[tab(Some("teams.cloud.microsoft.mcas.ms"))]));
    }

    #[test]
    fn a_tab_on_the_plain_host_is_parked() {
        assert!(should_park(&[tab(Some("teams.cloud.microsoft"))]));
    }

    #[test]
    fn a_tab_on_the_other_teams_host_is_not_parked() {
        assert!(!should_park(&[tab(Some("teams.microsoft.com"))]));
    }

    #[tokio::test]
    async fn the_endpoint_transport_keeps_the_tab_while_the_session_uses_it() {
        let park = clock_used(PARK_DELAY);
        let transport = ParkingTransport {
            inner: session::CdpTransport::new("http://127.0.0.1:1"),
            park: park.clone(),
        };
        transport.hold(session::App::Teams, true);
        assert!(!park.due(Instant::now()));
        transport.hold(session::App::Teams, false);
        assert!(park.due(Instant::now()));
        let _ = transport.wake(session::App::Teams).await;
        assert!(!park.due(Instant::now()));
        *park.last_use.lock().unwrap() = Instant::now() - PARK_DELAY;
        let _ = transport.open(session::App::Teams, false).await;
        assert!(!park.due(Instant::now()));
    }

    #[test]
    fn no_teams_tab_or_no_host_means_no_park() {
        assert!(!should_park(&[]));
        assert!(!should_park(&[tab(None)]));
        let other = browser::Tab {
            app: None,
            ..tab(Some("teams.cloud.microsoft"))
        };
        assert!(!should_park(&[other]));
    }

    #[test]
    fn one_teams_tab_on_the_proxy_keeps_all_tabs_unparked() {
        let tabs = [
            tab(Some("teams.cloud.microsoft")),
            tab(Some("teams.cloud.microsoft.mcas.ms")),
        ];
        assert!(!should_park(&tabs));
    }

    #[test]
    fn a_wake_or_a_call_after_the_attempt_blocks_the_navigation() {
        let clock = ParkClock::new();
        let attempt = clock.mark_use();
        assert!(clock.may_navigate(attempt));
        clock.hold(true);
        assert!(!clock.may_navigate(attempt));
        clock.hold(false);
        clock.touch();
        assert!(!clock.may_navigate(attempt));
    }

    const FAST: Wait = Wait {
        settle: Duration::from_millis(60),
        check: Duration::from_millis(5),
    };

    fn parked_tab(parked: bool) -> Vec<browser::Tab> {
        vec![browser::Tab {
            parked,
            ..tab(Some("teams.cloud.microsoft"))
        }]
    }

    #[tokio::test]
    async fn a_tab_on_the_park_page_has_landed() {
        let clock = ParkClock::new();
        let attempt = clock.mark_use();
        let read = || async { Some(parked_tab(true)) };
        assert_eq!(landed(read, &clock, attempt, FAST).await, Attempt::Landed);
    }

    #[tokio::test]
    async fn a_tab_that_stays_on_teams_has_failed() {
        let clock = ParkClock::new();
        let attempt = clock.mark_use();
        let read = || async { Some(parked_tab(false)) };
        assert_eq!(landed(read, &clock, attempt, FAST).await, Attempt::Failed);
    }

    #[tokio::test]
    async fn an_unreadable_tab_list_says_nothing() {
        let clock = ParkClock::new();
        let attempt = clock.mark_use();
        let read = || async { None };
        assert_eq!(
            landed(read, &clock, attempt, FAST).await,
            Attempt::Inconclusive
        );
    }

    #[tokio::test]
    async fn a_tab_that_went_away_says_nothing() {
        let clock = ParkClock::new();
        let attempt = clock.mark_use();
        let read = || async { Some(Vec::new()) };
        assert_eq!(
            landed(read, &clock, attempt, FAST).await,
            Attempt::Inconclusive
        );
    }

    #[tokio::test]
    async fn a_tab_seen_on_teams_that_then_went_away_says_nothing() {
        let clock = ParkClock::new();
        let attempt = clock.mark_use();
        let reads = std::cell::Cell::new(0);
        let read = || {
            reads.set(reads.get() + 1);
            let first = reads.get() == 1;
            async move { Some(if first { parked_tab(false) } else { Vec::new() }) }
        };
        assert_eq!(
            landed(read, &clock, attempt, FAST).await,
            Attempt::Inconclusive
        );
    }

    #[tokio::test]
    async fn a_wake_during_the_wait_says_nothing() {
        let clock = ParkClock::new();
        let attempt = clock.mark_use();
        let read = || async {
            clock.touch();
            Some(parked_tab(false))
        };
        assert_eq!(
            landed(read, &clock, attempt, FAST).await,
            Attempt::Inconclusive
        );
    }

    #[test]
    fn a_wake_after_the_park_attempt_is_seen() {
        let clock = ParkClock::new();
        let attempt = clock.mark_use();
        assert!(!clock.used_since(attempt));
        clock.touch();
        assert!(clock.used_since(attempt));
    }

    #[test]
    fn parking_stops_after_repeated_failures() {
        let clock = ParkClock::new();
        for _ in 1..MAX_PARK_FAILURES {
            assert!(clock.keep_parking_after(false));
        }
        assert!(!clock.keep_parking_after(false));
        assert!(clock.given_up());
    }

    #[test]
    fn a_park_that_sticks_clears_the_failures() {
        let clock = ParkClock::new();
        for _ in 1..MAX_PARK_FAILURES {
            clock.keep_parking_after(false);
        }
        assert!(clock.keep_parking_after(true));
        assert!(clock.keep_parking_after(false));
        assert!(!clock.given_up());
    }

    #[test]
    fn a_browser_sleeps_only_after_the_sleep_window() {
        assert!(!clock_used(SLEEP_AFTER - Duration::from_secs(1)).sleep_due(Instant::now()));
        assert!(clock_used(SLEEP_AFTER).sleep_due(Instant::now()));
    }

    #[test]
    fn a_park_does_not_restart_the_sleep_clock() {
        let clock = clock_used(SLEEP_AFTER);
        let _ = clock.mark_use();
        assert!(clock.sleep_due(Instant::now()));
        clock.touch();
        assert!(!clock.sleep_due(Instant::now()));
    }

    #[test]
    fn sleep_waits_for_work_park_and_an_idle_tab() {
        assert_eq!(
            sleep_blocker(false, false, false, false, false, false, false, false),
            None
        );
        assert_eq!(
            sleep_blocker(true, false, false, false, false, false, false, false),
            Some("personal")
        );
        assert_eq!(
            sleep_blocker(false, true, false, false, false, false, false, false),
            Some("sign-in window")
        );
        assert_eq!(
            sleep_blocker(false, false, true, false, false, false, false, false),
            Some("tab held")
        );
        assert_eq!(
            sleep_blocker(false, false, false, true, false, false, false, false),
            Some("MCAS")
        );
        assert_eq!(
            sleep_blocker(false, false, false, false, true, false, false, false),
            Some("guest tenant")
        );
        assert_eq!(
            sleep_blocker(false, false, false, false, false, true, false, false),
            Some("sign-in pending")
        );
        assert_eq!(
            sleep_blocker(false, false, false, false, false, false, true, false),
            Some("tab is not parked")
        );
        assert_eq!(
            sleep_blocker(false, false, false, false, false, false, false, true),
            Some("browser busy")
        );
    }
}
