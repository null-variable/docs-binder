//! Keeps drawn tiles within a memory budget.

use std::{
    collections::{BTreeMap, HashMap},
    hash::{DefaultHasher, Hash, Hasher},
};

use layout::pages::Page;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TileKey {
    pub document: u64,
    pub page: usize,
    /// Changes with what is on the page, see [`content`].
    pub content: u64,
    /// Bits of the resolution in dots per inch.
    pub dpi: u32,
    pub column: u32,
    pub row: u32,
}

/// Hash of everything drawn on a page.
pub fn content(page: &Page) -> u64 {
    let mut hasher = DefaultHasher::new();
    page.hash(&mut hasher);
    hasher.finish()
}

struct Entry<T> {
    tile: T,
    bytes: usize,
    used: u64,
}

/// Drops the tiles that were not used for the longest time once they exceed the budget.
pub struct TileCache<T> {
    tiles: HashMap<TileKey, Entry<T>>,
    /// Keys by when they were last used.
    order: BTreeMap<u64, TileKey>,
    clock: u64,
    bytes: usize,
    budget: usize,
}

impl<T> TileCache<T> {
    /// `budget` is in bytes.
    pub fn new(budget: usize) -> Self {
        Self {
            tiles: HashMap::new(),
            order: BTreeMap::new(),
            clock: 0,
            bytes: 0,
            budget,
        }
    }

    pub fn get(&mut self, key: &TileKey) -> Option<&T> {
        let entry = self.tiles.get_mut(key)?;
        self.order.remove(&entry.used);
        self.clock += 1;
        entry.used = self.clock;
        self.order.insert(entry.used, *key);
        Some(&entry.tile)
    }

    /// Returns the tiles that had to go, whose textures the caller may have to free.
    pub fn insert(&mut self, key: TileKey, tile: T, bytes: usize) -> Vec<T> {
        let mut dropped: Vec<T> = self.remove(&key).into_iter().collect();
        self.clock += 1;
        let used = self.clock;
        self.order.insert(used, key);
        self.tiles.insert(key, Entry { tile, bytes, used });
        self.bytes += bytes;
        // The new tile stays even if it alone exceeds the budget, or it would be drawn forever.
        while self.bytes > self.budget && self.tiles.len() > 1 {
            let Some((_, oldest)) = self.order.first_key_value() else {
                break;
            };
            let oldest = *oldest;
            dropped.extend(self.remove(&oldest));
        }
        dropped
    }

    fn remove(&mut self, key: &TileKey) -> Option<T> {
        let entry = self.tiles.remove(key)?;
        self.order.remove(&entry.used);
        self.bytes -= entry.bytes;
        Some(entry.tile)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use layout::pages::Item;

    #[test]
    fn the_longest_unused_tiles_go_first() {
        let key = |column| TileKey {
            document: 1,
            page: 0,
            content: 0,
            dpi: 96f32.to_bits(),
            column,
            row: 0,
        };
        let mut cache = TileCache::new(30);
        for column in 0..3 {
            assert!(cache.insert(key(column), column, 10).is_empty());
        }
        assert_eq!(cache.get(&key(0)), Some(&0));
        assert_eq!(cache.insert(key(3), 3, 10), [1]);
        // Replacing a tile frees its room first.
        assert_eq!(cache.insert(key(3), 4, 10), [3]);
        assert_eq!(cache.insert(key(4), 5, 40), [2, 0, 4]);
        assert_eq!(cache.get(&key(4)), Some(&5));
        assert_eq!(
            (cache.tiles.len(), cache.order.len(), cache.bytes),
            (1, 1, 40)
        );
    }

    #[test]
    fn content_follows_what_is_drawn() {
        let page = |x| Page {
            width: 100,
            height: 100,
            items: vec![Item::Rule {
                x,
                y: 0,
                width: 10,
                height: 10,
                color: 0,
            }],
        };
        assert_eq!(content(&page(1)), content(&page(1)));
        assert_ne!(content(&page(1)), content(&page(2)));
    }
}
