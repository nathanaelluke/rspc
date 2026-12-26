use std::collections::VecDeque;

#[derive(Debug)]
pub struct RingVec<const LEN: usize, T> {
    inner: VecDeque<T>,
}

impl<const LEN: usize, T> Default for RingVec<LEN, T> {
    fn default() -> Self {
        Self {
            inner: VecDeque::default(),
        }
    }
}

impl<const LEN: usize, T> RingVec<LEN, T> {
    pub fn push(&mut self, item: T) {
        self.inner.push_back(item);
        if self.inner.len() > LEN {
            self.inner.pop_front();
        }
    }

    #[cfg(any(debug_assertions, test))]
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.inner.iter()
    }

    #[cfg(debug_assertions)]
    pub fn clear(&mut self) {
        self.inner.clear();
    }

    pub fn last(&self) -> Option<&T> {
        self.inner.back()
    }
}

#[cfg(test)]
mod tests {
    use super::RingVec;

    #[test]
    fn drops_the_oldest_item_when_full() {
        let mut ring = RingVec::<3, usize>::default();

        for item in 1..=4 {
            ring.push(item);
        }

        assert_eq!(ring.iter().copied().collect::<Vec<_>>(), [2, 3, 4]);
    }
}
