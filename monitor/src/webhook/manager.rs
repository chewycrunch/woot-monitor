use crate::{
    config::WebhookConfig,
    proxy::ProxyManager,
    webhook::{discord::DiscordWebhook, WebhookPayload},
};
use std::fmt;
use std::sync::Arc;
use tracing::warn;

/// Reviews an offer needs, alongside an ASIN, to count as verified.
pub const MIN_REVIEWS: u32 = 200;

// @spec ROUTING-023, ROUTING-024
/// Reduces text to its lowercased words, space-delimited and space-padded, so
/// `contains` matches whole words only: " nest " does not occur in " honest ",
/// while a multi-word keyword like "instant pot" survives as one string.
fn normalize(text: &str) -> String {
    let mut normalized = String::from(" ");

    for word in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        normalized.push_str(&word.to_lowercase());
        normalized.push(' ');
    }

    normalized
}

/// Which of an entry's endpoints a delivery went to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    Verified,
    Unverified,
    Watchlist,
}

impl fmt::Display for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Channel::Verified => "verified",
            Channel::Unverified => "unverified",
            Channel::Watchlist => "watchlist",
        })
    }
}

/// A delivery that did not complete. Identifies the endpoint by its entry
/// and channel, never by its URL, which is a credential.
#[derive(Debug)]
pub struct DeliveryFailure {
    pub entry: String,
    pub channel: Channel,
    pub status: Option<u16>,
    pub error: String,
}

/// An endpoint, labelled with the entry and channel it was configured under.
struct Endpoint {
    entry: String,
    channel: Channel,
    hook: DiscordWebhook,
}

impl Endpoint {
    // @spec ROUTING-031
    /// Delivers, reporting a failure rather than retrying it.
    async fn deliver_or_report(&self, payload: WebhookPayload) {
        if let Err(failure) = self.deliver(payload).await {
            warn!(
                entry = %failure.entry,
                channel = %failure.channel,
                status = ?failure.status,
                error = %failure.error,
                "Webhook delivery failed"
            );
        }
    }

    // @spec ROUTING-031, ROUTING-034
    async fn deliver(&self, payload: WebhookPayload) -> Result<(), DeliveryFailure> {
        self.hook.send(payload).await.map_err(|e| DeliveryFailure {
            entry: self.entry.clone(),
            channel: self.channel,
            status: e.status().map(|status| status.as_u16()),
            error: e.to_string(),
        })
    }
}

pub struct WebhookManager {
    proxy_manager: Arc<ProxyManager>,
    unverified: Vec<Endpoint>,
    verified: Vec<Endpoint>,
    watchlist: Vec<(Endpoint, Vec<String>, Vec<String>)>,
}

pub struct ItemInfo {
    pub total_reviews: Option<u32>,
    pub asin: Option<String>,
    pub title: String,
}

impl WebhookManager {
    pub fn new(proxy_manager: Arc<ProxyManager>) -> Self {
        Self {
            proxy_manager,
            unverified: Vec::new(),
            verified: Vec::new(),
            watchlist: Vec::new(),
        }
    }

    fn endpoint(&self, entry: &str, channel: Channel, url: &str) -> Endpoint {
        Endpoint {
            entry: entry.to_string(),
            channel,
            hook: DiscordWebhook::new(Arc::clone(&self.proxy_manager), url.to_string()),
        }
    }

    // @spec ROUTING-025, ROUTING-033, CONFIG-013
    pub fn register_from_configs(&mut self, configs: Vec<WebhookConfig>) {
        for cfg in configs {
            if let Some(url) = &cfg.unverified_url {
                let hook = self.endpoint(&cfg.name, Channel::Unverified, url);
                self.unverified.push(hook);
            }

            if let Some(url) = &cfg.verified_url {
                let hook = self.endpoint(&cfg.name, Channel::Verified, url);
                self.verified.push(hook);
            }

            if let Some(url) = &cfg.watchlist_url {
                let hook = self.endpoint(&cfg.name, Channel::Watchlist, url);
                // Normalized once here rather than per offer. Keywords that
                // are punctuation-only normalize to " " and would match every
                // title, so they are dropped instead.
                let keywords: Vec<String> = cfg
                    .keywords
                    .clone()
                    .unwrap_or_default()
                    .iter()
                    .map(|keyword| normalize(keyword))
                    .filter(|keyword| keyword != " ")
                    .collect();
                let asins = cfg.asins.clone().unwrap_or_default();

                self.watchlist.push((hook, keywords, asins));
            }
        }
    }

    // @spec ROUTING-010, ROUTING-011, ROUTING-012, ROUTING-013, ROUTING-020, ROUTING-021, ROUTING-022, ROUTING-026, ROUTING-030, ROUTING-031, ROUTING-032, ROUTING-033
    pub async fn broadcast(&self, payload: WebhookPayload, item_info: ItemInfo) {
        // Exclusive: an offer is one or the other, never both. A failed details
        // scrape yields no ASIN, so it lands as unverified rather than erroring.
        if item_info.asin.is_some() && item_info.total_reviews.unwrap_or(0) >= MIN_REVIEWS {
            for hook in &self.verified {
                hook.deliver_or_report(payload.clone()).await;
            }
        } else {
            for hook in &self.unverified {
                hook.deliver_or_report(payload.clone()).await;
            }
        }

        // Independent of the split above: a keyword match is an explicit
        // request, so it is not gated on the offer being verified.
        let hooks: Vec<&Endpoint> = {
            let title = normalize(&item_info.title);
            let asin_lower = item_info.asin.as_ref().map(|asin| asin.to_lowercase());

            self.watchlist
                .iter()
                .filter(|(_, keywords, asins)| {
                    keywords.iter().any(|keyword| title.contains(keyword))
                        || asins
                            .iter()
                            .map(|asin| asin.to_lowercase())
                            .any(|asin| Some(asin) == asin_lower)
                })
                .map(|(hook, _, _)| hook)
                .collect()
        };

        for hook in hooks {
            hook.deliver_or_report(payload.clone()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::webhook::discord::{DiscordPayload, DELIVERY_TIMEOUT};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Stands in for the webhook token a real endpoint URL carries.
    const TOKEN: &str = "not-a-real-webhook-token";

    /// Serves one connection: answers with `response`, or with nothing at all
    /// when it is `None`. Returns an endpoint URL carrying [`TOKEN`].
    async fn serve_once(response: Option<&'static str>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request).await;
            match response {
                Some(response) => socket.write_all(response.as_bytes()).await.unwrap(),
                None => tokio::time::sleep(Duration::from_secs(60)).await,
            }
        });

        format!("http://{addr}/api/webhooks/123/{TOKEN}")
    }

    fn endpoint(url: String, timeout: Duration) -> Endpoint {
        Endpoint {
            entry: "deals".to_string(),
            channel: Channel::Unverified,
            hook: DiscordWebhook::new(Arc::new(ProxyManager::new_from_file("")), url)
                .with_timeout(timeout),
        }
    }

    fn payload() -> WebhookPayload {
        WebhookPayload::Discord(DiscordPayload::default())
    }

    const RATE_LIMITED: &str = "HTTP/1.1 429 Too Many Requests\r\ncontent-length: 0\r\n\r\n";

    // @spec ROUTING-031
    /// The status is what separates a rate limit from a deleted webhook.
    #[tokio::test]
    async fn a_failed_delivery_reports_its_entry_channel_and_status() {
        let url = serve_once(Some(RATE_LIMITED)).await;

        let failure = endpoint(url, DELIVERY_TIMEOUT)
            .deliver(payload())
            .await
            .unwrap_err();

        assert_eq!(failure.entry, "deals");
        assert_eq!(failure.channel, Channel::Unverified);
        assert_eq!(failure.status, Some(429));
    }

    // @spec ROUTING-034
    /// reqwest's error text names the URL, and a webhook URL is a credential.
    #[tokio::test]
    async fn a_failure_report_never_carries_the_endpoint_url() {
        let url = serve_once(Some(RATE_LIMITED)).await;

        let failure = endpoint(url, DELIVERY_TIMEOUT)
            .deliver(payload())
            .await
            .unwrap_err();

        assert!(
            !format!("{failure:?}").contains(TOKEN),
            "report leaks the webhook token: {failure:?}"
        );
    }

    // @spec ROUTING-035
    #[test]
    fn the_delivery_timeout_is_ten_seconds() {
        assert_eq!(DELIVERY_TIMEOUT, Duration::from_secs(10));
    }

    // @spec ROUTING-035
    /// An endpoint that never answers would otherwise stall the poll.
    #[tokio::test]
    async fn an_endpoint_that_never_answers_fails_at_the_timeout() {
        let url = serve_once(None).await;
        let endpoint = endpoint(url, Duration::from_millis(200));

        let outcome = tokio::time::timeout(Duration::from_secs(5), endpoint.deliver(payload()))
            .await
            .expect("delivery was not abandoned at its timeout");

        assert!(outcome.is_err());
    }

    /// Keywords are stored normalized, so a match is `contains` on the title.
    fn matches(keyword: &str, title: &str) -> bool {
        normalize(title).contains(&normalize(keyword))
    }

    // @spec ROUTING-023
    #[test]
    fn matches_a_single_word_anywhere_in_the_title() {
        assert!(matches("ninja", "Ninja Professional Blender"));
        assert!(matches("ninja", "Refurbished Ninja"));
    }

    // @spec ROUTING-023
    /// The previous matcher split the title into whole words and looked each
    /// keyword up, so every multi-word entry in a config could never fire.
    #[test]
    fn matches_multi_word_keywords() {
        assert!(matches("instant pot", "Instant Pot Duo 6qt"));
        assert!(matches("6700 xt", "AMD Radeon RX 6700 XT 12GB"));
    }

    // @spec ROUTING-024
    /// Punctuation is a word break on both sides, not a deletion, so "g.skill"
    /// and "gskill" stay distinct tokens. That is why a config wanting both
    /// spellings has to list both, as this one does.
    #[test]
    fn treats_punctuation_as_a_word_break() {
        assert!(matches("g.skill", "G.SKILL Trident Z 32GB"));
        assert!(matches("g.skill", "G Skill Trident Z"));
        assert!(matches("gskill", "GSKILL Trident Z"));

        assert!(!matches("g.skill", "GSKILL Trident Z"));
        assert!(!matches("gskill", "G.Skill Trident Z"));
    }

    // @spec ROUTING-023
    #[test]
    fn ignores_case_on_both_sides() {
        assert!(matches("DEWALT", "dewalt drill"));
    }

    // @spec ROUTING-023
    /// Substring matching without word boundaries would fire "nest" on
    /// "Honest", which is why the normalized forms are space-padded.
    #[test]
    fn does_not_match_inside_a_longer_word() {
        assert!(!matches("nest", "The Honest Company Wipes"));
        assert!(!matches("shark", "Sharkskin Wallet"));
    }

    // @spec ROUTING-023
    #[test]
    fn does_not_match_a_different_word() {
        assert!(!matches("dyson", "Shark Vacuum"));
    }

    // @spec ROUTING-025
    /// A keyword of only punctuation normalizes to " ", which every title
    /// contains, so registration drops those rather than matching everything.
    #[test]
    fn punctuation_only_keywords_normalize_to_a_bare_space() {
        assert_eq!(normalize("---"), " ");
        assert_eq!(normalize(""), " ");
    }
}
