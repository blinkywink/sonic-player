//! Album covers in memory: sharp ones for what was on screen last, and a small
//! copy of every cover, so a tile never goes blank while its sharp one reloads.

use std::collections::{HashMap, HashSet, VecDeque};

/// Small copies kept (about 100 KB each).
const MAX_SMALL: usize = 500;

pub struct Covers<T> {
    sharp: HashMap<String, T>,
    small: HashMap<String, T>,
    /// Sharp covers, the one seen longest ago first.
    order: VecDeque<String>,
}

impl<T: Clone> Covers<T> {
    pub fn new() -> Self {
        Self { sharp: HashMap::new(), small: HashMap::new(), order: VecDeque::new() }
    }

    /// The best cover there is right now.
    pub fn get(&self, key: &str) -> Option<&T> {
        self.sharp.get(key).or_else(|| self.small.get(key))
    }

    pub fn is_sharp(&self, key: &str) -> bool {
        self.sharp.contains_key(key)
    }

    pub fn has_small(&self, key: &str) -> bool {
        self.small.contains_key(key)
    }

    /// Keeps a sharp cover and its small copy. Returns the covers that lost their
    /// sharp version to make room.
    pub fn store(&mut self, key: &str, sharp: T, small: T, limit: usize) -> Vec<String> {
        self.store_small(key, small);
        self.sharp.insert(key.to_owned(), sharp);
        self.touch(key);
        let mut dropped = Vec::new();
        while self.order.len() > limit.max(1)
            && let Some(old) = self.order.pop_front()
        {
            self.sharp.remove(&old);
            dropped.push(old);
        }
        dropped
    }

    /// Returns whether the small copy was kept (there's a limit for huge libraries).
    pub fn store_small(&mut self, key: &str, small: T) -> bool {
        if self.small.len() >= MAX_SMALL && !self.small.contains_key(key) {
            return false;
        }
        self.small.insert(key.to_owned(), small);
        true
    }

    /// This cover is on screen: it's the last one to go.
    pub fn touch(&mut self, key: &str) {
        if self.sharp.contains_key(key) && self.order.back().is_none_or(|last| last != key) {
            self.order.retain(|other| other != key);
            self.order.push_back(key.to_owned());
        }
    }

    /// Drops one sharp cover (the small copy stays until a new one is there).
    pub fn forget_sharp(&mut self, key: &str) {
        self.sharp.remove(key);
        self.order.retain(|other| other != key);
    }

    /// Drops all sharp covers except `keep`, and returns which ones.
    pub fn keep_only(&mut self, keep: &HashSet<String>) -> Vec<String> {
        let (kept, dropped): (Vec<_>, Vec<_>) = self.order.drain(..).partition(|key| keep.contains(key));
        self.order = kept.into();
        for key in &dropped {
            self.sharp.remove(key);
        }
        dropped
    }

    pub fn remove(&mut self, key: &str) {
        self.forget_sharp(key);
        self.small.remove(key);
    }

    pub fn clear(&mut self) {
        *self = Self::new();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrolling_back_never_shows_an_empty_cover() {
        let mut covers = Covers::new();
        for index in 0..77 {
            covers.store(&index.to_string(), "sharp", "small", 60);
        }
        assert_eq!(covers.get("0"), Some(&"small"));
        assert_eq!(covers.get("76"), Some(&"sharp"));
        assert!((0..77).all(|index| covers.get(&index.to_string()).is_some()));
    }

    #[test]
    fn covers_on_screen_go_last() {
        let mut covers = Covers::new();
        covers.store("a", 1, 0, 2);
        covers.store("b", 1, 0, 2);
        covers.touch("a");
        assert_eq!(covers.store("c", 1, 0, 2), ["b"]);
        assert!(covers.is_sharp("a") && !covers.is_sharp("b"));
    }

    #[test]
    fn the_background_keeps_small_copies() {
        let mut covers = Covers::new();
        covers.store("a", 1, 0, 9);
        covers.store("b", 1, 0, 9);
        assert_eq!(covers.keep_only(&HashSet::from(["b".to_owned()])), ["a"]);
        assert_eq!((covers.get("a"), covers.get("b")), (Some(&0), Some(&1)));
    }

    #[test]
    fn small_copies_keep_their_shape() {
        let art = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(640, 320);
        let small = crate::shrink(&art, 160);
        assert_eq!((small.width(), small.height()), (160, 80));
        let tiny = crate::shrink(&small, 200);
        assert_eq!((tiny.width(), tiny.height()), (160, 80));
    }
}
