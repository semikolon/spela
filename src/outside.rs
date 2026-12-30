//! Everything spela asks of the world outside: the services it searches, the trackers it asks for
//! peers, the room it wants left on the disk. One place, so that `tests/plays` can run the whole
//! server against a small world of its own on this machine. Only a debug build can be pointed
//! elsewhere; in a release build these are what they say.

/// The address to ask for `url`. With `SPELA_OUTSIDE=http://127.0.0.1:9000` in a debug build,
/// `https://api.example.com/x` becomes `http://127.0.0.1:9000/api.example.com/x`.
pub fn url(url: &str) -> String {
    #[cfg(debug_assertions)]
    if let (Ok(world), Some(rest)) = (std::env::var("SPELA_OUTSIDE"), url.strip_prefix("https://"))
    {
        return format!("{world}/{rest}");
    }
    url.to_string()
}

/// The trackers every torrent is announced to.
pub fn trackers() -> Vec<String> {
    #[cfg(debug_assertions)]
    if let Ok(own) = std::env::var("SPELA_TRACKERS") {
        return own.split_whitespace().map(String::from).collect();
    }
    crate::search::PUBLIC_TRACKERS
        .iter()
        .map(|t| t.to_string())
        .collect()
}

/// The room on the disk in MB, when a test says how much there is.
pub fn pretended_free_mb() -> Option<u64> {
    #[cfg(debug_assertions)]
    return std::env::var("SPELA_FREE_MB").ok()?.parse().ok();
    #[cfg(not(debug_assertions))]
    None
}

/// An HTTP client that asks the world outside through [`url`].
#[derive(Clone)]
pub struct Client(pub reqwest::Client);

impl Client {
    pub fn get(&self, to: impl AsRef<str>) -> reqwest::RequestBuilder {
        self.0.get(url(to.as_ref()))
    }

    pub fn post(&self, to: impl AsRef<str>) -> reqwest::RequestBuilder {
        self.0.post(url(to.as_ref()))
    }
}
