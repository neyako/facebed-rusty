use crate::config::Config;
use crate::fetch::Fetcher;
use std::sync::Arc;

pub mod comment;
pub mod json_post;
pub mod photo_set;
pub mod photocom;
pub mod reels;
pub mod single_photo;
pub mod stories;
pub mod util;
pub mod video_watch;

#[cfg(test)]
mod fixtures;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostContext {
    pub author_name: String,
    pub text: String,
    pub url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReactionKind {
    Like,
    Love,
    Care,
    Haha,
    Wow,
    Sad,
    Angry,
}

impl ReactionKind {
    pub fn emoji(self) -> &'static str {
        match self {
            Self::Like => "👍",
            Self::Love => "❤️",
            Self::Care => "🤗",
            Self::Haha => "😂",
            Self::Wow => "😮",
            Self::Sad => "😢",
            Self::Angry => "😡",
        }
    }

    pub fn from_id_or_name(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "1635855486666999" | "like" => Some(Self::Like),
            "1678524932434102" | "love" => Some(Self::Love),
            "613557422527858" | "care" => Some(Self::Care),
            "115940658764963" | "haha" => Some(Self::Haha),
            "478547315650144" | "wow" => Some(Self::Wow),
            "908563459236466" | "sad" => Some(Self::Sad),
            "444813342392137" | "angry" => Some(Self::Angry),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ParsedPost {
    pub author_name: String,
    pub author_id: Option<String>,
    pub author_handle: Option<String>,
    pub author_avatar_url: Option<String>,
    pub context: Option<PostContext>,
    pub text: String,
    /// Let trusted FB-authored Markdown render in Discord embed descriptions.
    pub allow_discord_markdown: bool,
    pub image_links: Vec<String>,
    pub url: String,
    pub date: i64,
    pub likes: String,
    pub top_reaction_ids: Vec<ReactionKind>,
    pub comments: String,
    pub shares: String,
    pub video_links: Vec<String>,
    /// Preview/thumbnail for a video. Used as the embed image when the video
    /// itself is too big to inline (Discord's ~25 MB media proxy limit).
    pub thumbnail: Option<String>,
    pub photo_set: Option<PhotoSet>,
}

/// A photo grid the post page cut short: Facebook renders five photos and
/// loads the rest from `/media/set/?set=<token>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhotoSet {
    pub token: String,
    pub count: usize,
}

impl ParsedPost {
    /// Named vanity handle if valid, otherwise numeric author ID.
    pub fn display_handle(&self) -> Option<&str> {
        self.author_handle
            .as_deref()
            .filter(|handle| crate::fetch::is_named_handle(handle))
            .or(self.author_id.as_deref())
    }

    /// Token of the cut-short photo set while the gallery still lacks photos
    /// it has room for. A grid the page showed only videos of keeps its video
    /// card, so it is never filled in.
    pub fn missing_photo_set(&self) -> Option<&str> {
        let set = self.photo_set.as_ref()?;
        let wanted = set.count.min(crate::activity::MAX_GALLERY_MEDIA);
        let lacking = !self.image_links.is_empty() && self.image_links.len() < wanted;
        lacking.then_some(set.token.as_str())
    }

    /// Photos and videos the post has, counting a cut-short grid in full.
    pub fn media_count(&self) -> usize {
        let photos = self.photo_set.as_ref().map_or(0, |set| set.count);
        self.image_links.len().max(photos) + self.video_links.len()
    }

    /// Append the set's photos the post page left out. The post page carries
    /// larger renditions of the ones it has, so those are kept.
    pub fn add_photos(&mut self, photos: Vec<String>) {
        for photo in photos {
            let file = photo_file(&photo);
            if !self.image_links.iter().any(|u| photo_file(u) == file) {
                self.image_links.push(photo);
            }
        }
    }
}

fn photo_file(url: &str) -> &str {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    path.rsplit('/').next().unwrap_or(path)
}

pub struct ParserCtx {
    pub fetcher: Arc<Fetcher>,
    pub config: Arc<arc_swap::ArcSwap<Config>>,
}

impl ParserCtx {
    pub fn is_banned(&self, author_id: &str) -> bool {
        self.config
            .load()
            .banned_users
            .iter()
            .any(|b| b == author_id)
    }
}

pub fn banned_post(url: &str) -> ParsedPost {
    ParsedPost {
        author_name: "Banned".into(),
        author_id: None,
        author_handle: None,
        author_avatar_url: None,
        context: None,
        text: "This user is banned by the operators of this embed server".into(),
        allow_discord_markdown: false,
        image_links: Vec::new(),
        url: url.to_owned(),
        date: -1,
        likes: "null".into(),
        top_reaction_ids: Vec::new(),
        comments: "null".into(),
        shares: "null".into(),
        video_links: Vec::new(),
        thumbnail: None,
        photo_set: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_photo_set_skips_grids_the_page_showed_only_videos_of() {
        let mut post = banned_post("https://www.facebook.com/x");
        post.photo_set = Some(PhotoSet {
            token: "pcb.1".into(),
            count: 12,
        });
        post.video_links = vec!["https://cdn.example/v.mp4".into()];
        assert_eq!(post.missing_photo_set(), None);
        assert_eq!(post.media_count(), 13);

        post.image_links = vec!["https://cdn.example/1_n.jpg".into()];
        assert_eq!(post.missing_photo_set(), Some("pcb.1"));
    }

    #[test]
    fn add_photos_keeps_the_post_rendition_of_a_photo_it_already_has() {
        let mut post = banned_post("https://www.facebook.com/x");
        post.image_links = vec!["https://cdn.example/v/1_n.jpg?ctp=s1536x2048".into()];

        post.add_photos(vec![
            "https://cdn.example/v/1_n.jpg?ctp=s960x960".into(),
            "https://cdn.example/v/2_n.jpg?ctp=s960x960".into(),
        ]);

        assert_eq!(
            post.image_links,
            [
                "https://cdn.example/v/1_n.jpg?ctp=s1536x2048",
                "https://cdn.example/v/2_n.jpg?ctp=s960x960",
            ]
        );
    }

    #[test]
    fn banned_reload_takes_effect_after_swap() {
        let swap = Arc::new(arc_swap::ArcSwap::from_pointee(Config::default()));

        assert!(!swap.load().banned_users.iter().any(|b| b == "100012345"));

        let cfg = Config {
            banned_users: vec!["100012345".to_string()],
            ..Config::default()
        };
        swap.store(Arc::new(cfg));

        assert!(
            swap.load().banned_users.iter().any(|b| b == "100012345"),
            "swapping config must make the new banned id visible"
        );
    }
}
