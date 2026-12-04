//! /24 subnet allocation out of a configured pool ("10.127.0.0/16" -> 256 rooms).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

/// Pools shared by CIDR so every provider handing out the same pool sees one allocator.
static SHARED: OnceLock<Mutex<HashMap<String, Arc<SubnetPool>>>> = OnceLock::new();

pub struct SubnetPool {
    base: u32,
    prefix: u8,
    used: Mutex<HashSet<u32>>,
}

impl SubnetPool {
    pub fn new(cidr: &str) -> Result<Self, String> {
        let (base, prefix) = cidr
            .split_once('/')
            .ok_or_else(|| format!("invalid CIDR {cidr:?}"))?;
        let addr: std::net::Ipv4Addr = base
            .parse()
            .map_err(|_| format!("invalid base address {base:?}"))?;
        let prefix: u8 = prefix.parse().map_err(|_| format!("invalid prefix {prefix:?}"))?;
        if prefix > 24 || prefix < 8 {
            return Err(format!("prefix /{prefix} not supported; use /8 ..= /24"));
        }
        Ok(Self {
            base: u32::from(addr),
            prefix,
            used: Mutex::new(HashSet::new()),
        })
    }

    /// Get (or create) the shared pool for a CIDR.
    pub fn shared(cidr: &str) -> Result<Arc<Self>, String> {
        let registry = SHARED.get_or_init(|| Mutex::new(HashMap::new()));
        let mut pools = registry.lock().map_err(|_| "pool registry poisoned".to_string())?;
        if let Some(pool) = pools.get(cidr) {
            return Ok(pool.clone());
        }
        let pool = Arc::new(Self::new(cidr)?);
        pools.insert(cidr.to_string(), pool.clone());
        Ok(pool)
    }

    fn count(&self) -> u32 {
        1u32 << (24 - self.prefix)
    }

    /// Reserve the next free /24 and return it as "a.b.c.0/24".
    pub fn allocate(&self) -> Option<String> {
        let mut used = self.used.lock().ok()?;
        for i in 0..self.count() {
            if used.insert(i) {
                let addr = std::net::Ipv4Addr::from(self.base + (i << 8));
                return Some(format!("{addr}/24"));
            }
        }
        None
    }

    pub fn release(&self, subnet: &str) {
        if let Some(i) = self.index_of(subnet) {
            if let Ok(mut used) = self.used.lock() {
                used.remove(&i);
            }
        }
    }

    /// Re-mark a subnet as used (after restart, from the database).
    pub fn mark_used(&self, subnet: &str) -> bool {
        match self.index_of(subnet) {
            Some(i) => self
                .used
                .lock()
                .map(|mut used| used.insert(i))
                .unwrap_or(false),
            None => false,
        }
    }

    fn index_of(&self, subnet: &str) -> Option<u32> {
        let (base, prefix) = subnet.split_once('/')?;
        if prefix != "24" {
            return None;
        }
        let addr: std::net::Ipv4Addr = base.parse().ok()?;
        let value = u32::from(addr);
        if value < self.base || value & 0xff != 0 {
            return None;
        }
        let i = (value - self.base) >> 8;
        if i >= self.count() {
            return None;
        }
        Some(i)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocates_distinct_blocks_and_releases() {
        let pool = SubnetPool::new("10.127.0.0/16").unwrap();
        let a = pool.allocate().unwrap();
        let b = pool.allocate().unwrap();
        assert_eq!(a, "10.127.0.0/24");
        assert_eq!(b, "10.127.1.0/24");
        pool.release(&a);
        assert_eq!(pool.allocate().unwrap(), a);
        assert!(!pool.mark_used("192.168.1.0/24"));
        assert!(pool.mark_used("10.127.9.0/24"));
    }

    #[test]
    fn rejects_bad_pools() {
        assert!(SubnetPool::new("10.0.0.0/16").is_ok());
        assert!(SubnetPool::new("10.0.0.0/25").is_err());
        assert!(SubnetPool::new("nope").is_err());
    }
}
