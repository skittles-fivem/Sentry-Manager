//! A job's clips. Every change of a job makes a new list and leaves the one before as it was (the
//! snapshots and the service hold it): the clips are kept in blocks, so a change of one clip copies
//! its block and the list of blocks, not the 40,000 clips of a big job. What a change would
//! otherwise add up or look up over every clip (their size, whether an id is there) is kept here.

use super::normalize::Budget;
use super::Item;
use std::sync::Arc;

const BLOCK: usize = 256;

type Block = Vec<Arc<Item>>;

#[derive(Clone, Default)]
pub struct Items {
    /// each full but the last
    blocks: Arc<Vec<Arc<Block>>>,
    len: usize,
    /// their sizes, added up
    size: Budget,
    /// their ids go up from clip to clip (as this app gives them), so one is found by halving
    unsorted: bool,
}

impl std::fmt::Debug for Items {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl FromIterator<Arc<Item>> for Items {
    fn from_iter<T: IntoIterator<Item = Arc<Item>>>(it: T) -> Items {
        let mut out = Items::default();
        out.extend(it);
        out
    }
}

impl From<Vec<Arc<Item>>> for Items {
    fn from(v: Vec<Arc<Item>>) -> Items {
        v.into_iter().collect()
    }
}

impl Extend<Arc<Item>> for Items {
    fn extend<T: IntoIterator<Item = Arc<Item>>>(&mut self, it: T) {
        let mut it = it.into_iter().peekable();
        if it.peek().is_none() {
            return;
        }
        let blocks = Arc::make_mut(&mut self.blocks);
        let mut last = if self.len % BLOCK > 0 { blocks.pop().map(|b| Arc::try_unwrap(b).unwrap_or_else(|b| (*b).clone())) } else { None }.unwrap_or_default();
        let mut before: Option<Arc<Item>> = last.last().or_else(|| blocks.last().and_then(|b| b.last())).cloned();
        for item in it {
            self.unsorted |= before.as_ref().is_some_and(|b| b.id() >= item.id());
            self.size.plus(&item.budget);
            self.len += 1;
            before = Some(item.clone());
            last.push(item);
            if last.len() == BLOCK {
                blocks.push(Arc::new(std::mem::take(&mut last)));
            }
        }
        if !last.is_empty() {
            blocks.push(Arc::new(last));
        }
    }
}

impl std::ops::Index<usize> for Items {
    type Output = Arc<Item>;
    fn index(&self, n: usize) -> &Arc<Item> {
        &self.blocks[n / BLOCK][n % BLOCK]
    }
}

impl Items {
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn iter(&self) -> impl Iterator<Item = &Arc<Item>> + Clone + '_ {
        self.blocks.iter().flat_map(|b| b.iter())
    }
    pub fn get(&self, n: usize) -> Option<&Arc<Item>> {
        self.blocks.get(n / BLOCK)?.get(n % BLOCK)
    }
    pub fn last(&self) -> Option<&Arc<Item>> {
        self.blocks.last()?.last()
    }
    /// The clips from the `from`th on.
    pub fn after(&self, from: usize) -> impl Iterator<Item = &Arc<Item>> + Clone + '_ {
        (from..self.len).map(|n| &self[n])
    }
    /// Their sizes, added up (Item::budget).
    pub(super) fn size(&self) -> &Budget {
        &self.size
    }
    /// The very same list (not only one alike).
    pub(super) fn is(&self, o: &Items) -> bool {
        Arc::ptr_eq(&self.blocks, &o.blocks)
    }
    /// No two have the same id, seen from their order alone.
    pub(super) fn all_differ(&self) -> bool {
        !self.unsorted
    }
    /// Whether a clip after these has an id none of them has, seen without looking for it.
    pub(super) fn all_below(&self, id: &str) -> bool {
        !self.unsorted && self.last().is_none_or(|l| l.id() < id)
    }
    /// Another clip in the place of the `n`th, with the same id.
    pub(super) fn put(&mut self, n: usize, item: Arc<Item>) {
        let block = Arc::make_mut(&mut Arc::make_mut(&mut self.blocks)[n / BLOCK]);
        let was = &mut block[n % BLOCK];
        debug_assert_eq!(was.id(), item.id());
        self.size.minus(&was.budget);
        self.size.plus(&item.budget);
        *was = item;
    }
    /// Where the clip `id` is.
    pub fn position(&self, id: &str) -> Option<usize> {
        if self.unsorted {
            return self.iter().position(|i| i.id() == id);
        }
        let b = self.blocks.partition_point(|b| b[0].id() <= id).checked_sub(1)?;
        self.blocks[b].binary_search_by(|i| i.id().cmp(id)).ok().map(|n| b * BLOCK + n)
    }
}
