pub(crate) const CONNECT: &str = "connect";
pub(crate) const MEMBERSHIP: &str = "membership";
pub(crate) const STOP: &str = "stop";
pub(crate) const STOP_OWNED: &str = "stop-owned";
pub(crate) const CANCEL_SHUTDOWN: &str = "cancel-shutdown";
pub(crate) const ANNIVERSARY_REFRESH: &str = "anniversary-refresh";
pub(crate) const ANNIVERSARY_START: &str = "anniversary-start";
pub(crate) const CLIENT_SETTINGS: &str = "client-settings";
pub(crate) const RELEASE_OWNED: &str = "release-owned";
pub(crate) const APP_SETTINGS: &str = "app-settings";
pub(crate) const SCAN: &str = "scan";
pub(crate) const IMPORT: &str = "import";
pub(crate) const SEARCH: &str = "search";
pub(crate) const MAPPING: &str = "mapping";
pub(crate) const START: &str = "start";
pub(crate) const OPEN: &str = "open";
pub(crate) const RECONCILE: &str = "reconcile";

pub(crate) const ENGINE_ACTIONS: &[&str] = &[
    APP_SETTINGS,
    CANCEL_SHUTDOWN,
    START,
    ANNIVERSARY_START,
    RECONCILE,
    STOP,
    STOP_OWNED,
    RELEASE_OWNED,
];

pub(crate) const SERVICE_ACTIONS: &[&str] = &[
    CONNECT,
    ANNIVERSARY_REFRESH,
    MEMBERSHIP,
    CLIENT_SETTINGS,
    SCAN,
    IMPORT,
    SEARCH,
    MAPPING,
    OPEN,
];
