use crate::parsers::ParsedPost;
use crate::ttl_map::TtlMap;
use std::time::{Duration, Instant};

/// How long a rendered embed body is reused before re-scraping. Short on
/// purpose: reaction counts / edits within this window are not reflected.
pub const EMBED_CACHE_TTL: Duration = Duration::from_secs(90);
/// A post whose photo grid is still short (the set fetch failed or was
/// skipped) is retried sooner.
pub const PARTIAL_GALLERY_TTL: Duration = Duration::from_secs(15);
/// How long a post that no account could see is not looked up again. Short on
/// purpose: people fix a post's audience and paste the link again.
pub const FAILURE_TTL: Duration = Duration::from_secs(20);
/// Max distinct cached paths. Past this, the oldest entry is evicted on insert.
pub const EMBED_CACHE_MAX: usize = 512;

/// Rendered embeds, Activity posts and resolved share links, each kept for
/// [`EMBED_CACHE_TTL`], and why recent posts had no data ([`FAILURE_TTL`]).
pub struct EmbedCache {
    embeds: TtlMap<String>,
    activity: TtlMap<ParsedPost>,
    shares: TtlMap<String>,
    failures: TtlMap<String>,
}

impl Default for EmbedCache {
    fn default() -> Self {
        Self {
            embeds: TtlMap::new(EMBED_CACHE_TTL, EMBED_CACHE_MAX),
            activity: TtlMap::new(EMBED_CACHE_TTL, EMBED_CACHE_MAX),
            shares: TtlMap::new(EMBED_CACHE_TTL, EMBED_CACHE_MAX),
            failures: TtlMap::new(FAILURE_TTL, EMBED_CACHE_MAX),
        }
    }
}

impl EmbedCache {
    pub fn get_share(&mut self, path: &str, now: Instant) -> Option<String> {
        self.shares.get(path, now)
    }

    pub fn insert_share(&mut self, path: String, resolved: String, now: Instant) {
        self.shares.insert(path, resolved, now);
    }

    pub fn get_failure(&mut self, path: &str, now: Instant) -> Option<String> {
        self.failures.get(path, now)
    }

    pub fn insert_failure(&mut self, path: String, reason: String, now: Instant) {
        self.failures.insert(path, reason, now);
    }

    pub fn get(&mut self, key: &str, now: Instant) -> Option<String> {
        self.embeds.get(key, now)
    }

    pub fn insert(&mut self, key: &str, body: String, post: &ParsedPost, now: Instant) {
        self.embeds.insert_for(key, body, now, post_ttl(post));
    }

    pub fn get_activity(&mut self, id: &str, now: Instant) -> Option<ParsedPost> {
        self.activity.get(id, now)
    }

    pub fn get_activity_with_expiry(
        &mut self,
        id: &str,
        now: Instant,
    ) -> Option<(ParsedPost, Instant)> {
        self.activity.get_with_expiry(id, now)
    }

    pub fn insert_activity(&mut self, id: &str, post: ParsedPost, now: Instant) {
        let ttl = post_ttl(&post);
        self.activity.insert_for(id, post, now, ttl);
    }

    /// Bind an Activity alias entry expiring no later than `expires_at` so a
    /// share-alias lookup never extends the canonical entry's TTL.
    pub fn insert_activity_until(
        &mut self,
        id: &str,
        post: ParsedPost,
        now: Instant,
        expires_at: Instant,
    ) {
        if let Some(remaining) = expires_at.checked_duration_since(now) {
            self.activity.insert_for(id, post, now, remaining);
        }
    }
}

fn post_ttl(post: &ParsedPost) -> Duration {
    if post.missing_photo_set().is_some() {
        PARTIAL_GALLERY_TTL
    } else {
        EMBED_CACHE_TTL
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsers::{banned_post, PhotoSet};

    #[test]
    fn short_gallery_is_retried_sooner() {
        let mut cache = EmbedCache::default();
        let complete = banned_post("https://www.facebook.com/x");
        let mut short = complete.clone();
        short.image_links = vec!["https://cdn.example/1_n.jpg".into()];
        short.photo_set = Some(PhotoSet {
            token: "pcb.1".into(),
            count: 6,
        });
        let now = Instant::now();
        cache.insert_activity("complete", complete, now);
        cache.insert_activity("short", short, now);

        let later = now + PARTIAL_GALLERY_TTL + Duration::from_secs(1);
        assert!(cache.get_activity("complete", later).is_some());
        assert!(cache.get_activity("short", later).is_none());
    }
}
