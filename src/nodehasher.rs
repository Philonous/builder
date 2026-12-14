use rapidhash::v3::{RapidSecrets, RapidStreamHasherV3};

use crate::model::eval::{Lookup, ResolvedRef};
use crate::model::value::Ident;

// Increment when we change how we hash things
const HASHER_VERSION: u64 = 0;

const DEFAULT_SECRETS: RapidSecrets = RapidSecrets::seed(0x3fa91c07d2e8b564);

pub struct NodeHasher<'a> {
    pub ctx: ResolvedRef<'a>,
    state: RapidStreamHasherV3<'static>,
}

impl<'a> NodeHasher<'a> {
    pub fn new(ctx: ResolvedRef<'a>) -> Self {
        let mut this = Self {
            ctx,
            state: RapidStreamHasherV3::new(&DEFAULT_SECRETS),
        };
        this.add_u64(HASHER_VERSION);
        this
    }

    pub fn node(&mut self, name: &str) {
        self.add_str(name);
    }

    pub fn append_to_hash<T: HashNode>(&mut self, t: T) {
        t.hash_node(self)
    }

    fn add_bytes(&mut self, part: &[u8]) {
        self.state.write(part);
    }

    fn add_str(&mut self, s: &str) {
        self.add_u64(s.len() as u64);
        self.add_bytes(s.as_bytes());
    }

    fn add_u64(&mut self, part: u64) {
        self.add_bytes(&part.to_le_bytes());
    }

    pub fn append_iter_to_hash<I>(&mut self, items: I)
    where
        I: IntoIterator,
        I::IntoIter: ExactSizeIterator,
        I::Item: HashNode,
    {
        let iter = items.into_iter();
        self.add_u64(iter.len() as u64);
        for item in iter {
            item.hash_node(self);
        }
    }

    #[must_use]
    pub fn finish(self) -> u64 {
        self.state.finish()
    }
}

pub trait HashNode {
    fn hash_node(&self, h: &mut NodeHasher);
}

impl HashNode for str {
    fn hash_node(&self, h: &mut NodeHasher) {
        h.add_str(self);
    }
}

impl HashNode for Ident {
    fn hash_node(&self, h: &mut NodeHasher) {
        let str = &h.ctx.get(*self);
        h.add_str(str);
    }
}

impl<T: HashNode> HashNode for [T] {
    fn hash_node(&self, h: &mut NodeHasher) {
        h.append_iter_to_hash(self.iter());
    }
}

impl<T: HashNode + ?Sized> HashNode for &T {
    fn hash_node(&self, h: &mut NodeHasher) {
        {
            (*self).hash_node(h)
        }
    }
}

impl<T: HashNode> HashNode for Vec<T> {
    fn hash_node(&self, h: &mut NodeHasher) {
        self.as_slice().hash_node(h)
    }
}

impl HashNode for String {
    fn hash_node(&self, h: &mut NodeHasher) {
        self.as_str().hash_node(h)
    }
}

impl HashNode for u8 {
    fn hash_node(&self, h: &mut NodeHasher) {
        h.add_bytes(&[*self]);
    }
}

impl HashNode for bool {
    fn hash_node(&self, h: &mut NodeHasher) {
        h.add_bytes(&[u8::from(*self)])
    }
}

impl HashNode for usize {
    fn hash_node(&self, h: &mut NodeHasher) {
        h.append_to_hash(*self as u64);
    }
}

macro_rules! hash_node_le_bytes {
    ($($t:ty),*) => {
        $(
        impl HashNode for $t {
            fn hash_node(&self, h: &mut NodeHasher) {
                h.add_bytes(&self.to_le_bytes());
            }
        })*
    };
}

hash_node_le_bytes!(u16, u32, u64, i16, i32, i64);
