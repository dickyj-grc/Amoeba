//! Address ranges for apps' own networks. Without one, Docker takes a /16 or
//! /20 from its default pools for each network, which fit only about 30
//! bridge networks per host. Amoeba instead carves small blocks out of one
//! pool, so hundreds of apps fit with Docker's default settings.

use super::driver::DriverError;
use std::fmt;
use std::future::Future;
use std::net::Ipv4Addr;
use std::str::FromStr;

/// Where app networks' ranges come from, unless `AMOEBA_APP_SUBNET_POOL`
/// names another. Outside Docker's default pools (172.17–31/16 and
/// 192.168/16) and the common 10.0–10.10 ranges.
pub const DEFAULT_POOL: &str = "10.213.0.0/16";
pub const POOL_ENV: &str = "AMOEBA_APP_SUBNET_POOL";
/// A single-container app: 13 hosts after the network, broadcast and
/// Docker's gateway address. It needs two (the gateway and the app).
pub const CONTAINER_PREFIX: u8 = 28;
/// A compose app: 61 hosts, room for the gateway and many services or replicas.
pub const COMPOSE_PREFIX: u8 = 26;
/// How many blocks to try when Docker says one overlaps another network,
/// e.g. one created at the same moment by another app's start.
const ATTEMPTS: usize = 5;
/// Held from listing the ranges in use until the network exists. Apps that
/// start together would otherwise all choose the same block, and some would
/// run out of attempts.
static CHOOSING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// An IPv4 range in CIDR form, its address always the first of the block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ipv4Net {
    start: u32,
    prefix: u8,
}

impl Ipv4Net {
    pub fn new(addr: Ipv4Addr, prefix: u8) -> Option<Self> {
        (prefix <= 32).then(|| Self {
            start: u32::from(addr) & mask(prefix),
            prefix,
        })
    }

    fn size(&self) -> u64 {
        1u64 << (32 - self.prefix)
    }

    fn end(&self) -> u64 {
        self.start as u64 + self.size() - 1
    }

    pub fn overlaps(&self, other: &Ipv4Net) -> bool {
        (self.start as u64) <= other.end() && (other.start as u64) <= self.end()
    }
}

fn mask(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    }
}

impl FromStr for Ipv4Net {
    type Err = String;

    /// `a.b.c.d/n`. Host bits are cleared, as Docker reports them.
    fn from_str(s: &str) -> Result<Self, String> {
        let (addr, prefix) = s
            .trim()
            .split_once('/')
            .ok_or_else(|| format!("{s:?} is not in a.b.c.d/n form"))?;
        let addr: Ipv4Addr = addr
            .parse()
            .map_err(|_| format!("{s:?} has no valid IPv4 address"))?;
        let prefix: u8 = prefix
            .parse()
            .map_err(|_| format!("{s:?} has no valid prefix length"))?;
        Ipv4Net::new(addr, prefix).ok_or_else(|| format!("{s:?} has a prefix longer than 32"))
    }
}

impl fmt::Display for Ipv4Net {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", Ipv4Addr::from(self.start), self.prefix)
    }
}

/// The first `/prefix` block of `pool` that overlaps nothing in `used`.
/// `None` when the pool is full or smaller than one block.
pub fn next_free(pool: Ipv4Net, prefix: u8, used: &[Ipv4Net]) -> Option<Ipv4Net> {
    if prefix < pool.prefix || prefix > 30 {
        return None;
    }
    let step = 1u64 << (32 - prefix);
    let mut taken: Vec<(u64, u64)> = used
        .iter()
        .filter(|u| u.overlaps(&pool))
        .map(|u| (u.start as u64, u.end()))
        .collect();
    taken.sort_unstable();
    let mut start = pool.start as u64;
    // One pass in address order: a range that begins after the candidate
    // block ends means the block is free.
    for (first, last) in taken {
        if first > start + step - 1 {
            break;
        }
        if last >= start {
            // Skip past the network in the way, to the next aligned block.
            start = (last + 1).div_ceil(step) * step;
        }
    }
    (start + step - 1 <= pool.end()).then_some(Ipv4Net {
        start: start as u32,
        prefix,
    })
}

/// The pool to carve from: `AMOEBA_APP_SUBNET_POOL`, else [`DEFAULT_POOL`].
pub fn pool() -> Result<Ipv4Net, DriverError> {
    let value = std::env::var(POOL_ENV)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_POOL.to_string());
    value
        .parse()
        .map_err(|e| DriverError::Unavailable(format!("{POOL_ENV}: {e}")))
}

/// Docker's answer when a requested range clashes with an existing network.
pub fn is_overlap_error(message: &str) -> bool {
    message.to_ascii_lowercase().contains("overlaps")
}

/// IPv4 ranges among Docker's `IPAM.Config[].Subnet` values; IPv6 and
/// unparsable ones are skipped.
pub fn parse_used<'a>(subnets: impl IntoIterator<Item = &'a str>) -> Vec<Ipv4Net> {
    subnets.into_iter().filter_map(|s| s.parse().ok()).collect()
}

/// Creates a network with the first free `/prefix` block of the pool.
/// `used` lists the ranges Docker's networks hold now; `create` makes the
/// network, with `None` letting Docker choose, as before, when the pool is
/// full. A block Docker refuses as overlapping is skipped for the next.
pub async fn create_with_free_subnet<U, UF, C, CF>(
    prefix: u8,
    used: U,
    create: C,
) -> Result<(), DriverError>
where
    U: Fn() -> UF,
    UF: Future<Output = Result<Vec<Ipv4Net>, DriverError>>,
    C: Fn(Option<Ipv4Net>) -> CF,
    CF: Future<Output = Result<(), DriverError>>,
{
    let pool = pool()?;
    let mut refused = Vec::new();
    let _turn = CHOOSING.lock().await;
    for _ in 0..ATTEMPTS {
        let mut taken = used().await?;
        taken.extend(refused.iter().copied());
        let Some(block) = next_free(pool, prefix, &taken) else {
            tracing::warn!(%pool, "the app network pool is full; Docker picks the range");
            return create(None).await;
        };
        match create(Some(block)).await {
            Err(e) if is_overlap_error(&e.to_string()) => {
                tracing::debug!(%block, "range taken meanwhile; trying the next");
                refused.push(block);
            }
            result => return result,
        }
    }
    Err(DriverError::Unavailable(format!(
        "no free /{prefix} range in {pool} after {ATTEMPTS} attempts"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(s: &str) -> Ipv4Net {
        s.parse().unwrap()
    }

    #[test]
    fn parses_and_prints_cidrs() {
        assert_eq!(net("10.213.0.0/16").to_string(), "10.213.0.0/16");
        // Host bits are cleared.
        assert_eq!(net("10.213.5.7/28").to_string(), "10.213.5.0/28");
        assert_eq!(net(" 0.0.0.0/0 ").to_string(), "0.0.0.0/0");
        for bad in [
            "10.213.0.0",
            "10.213.0/16",
            "10.213.0.0/33",
            "fd00::/64",
            "x/8",
        ] {
            assert!(bad.parse::<Ipv4Net>().is_err(), "{bad}");
        }
    }

    #[test]
    fn overlap_is_symmetric_and_exact() {
        let pool = net("10.213.0.0/16");
        assert!(pool.overlaps(&net("10.213.200.16/28")));
        assert!(net("10.213.200.16/28").overlaps(&pool));
        assert!(!net("10.213.0.0/28").overlaps(&net("10.213.0.16/28")));
        assert!(net("10.0.0.0/8").overlaps(&net("10.213.0.0/28")));
        assert!(!pool.overlaps(&net("10.214.0.0/16")));
    }

    // @lat: [[gateway#Gateway is the only way in#Small ranges from one pool]]
    #[test]
    fn picks_the_first_free_block() {
        let pool = net("10.213.0.0/16");
        assert_eq!(next_free(pool, 28, &[]), Some(net("10.213.0.0/28")));

        let used = [net("10.213.0.0/28"), net("10.213.0.32/28")];
        assert_eq!(next_free(pool, 28, &used), Some(net("10.213.0.16/28")));

        // A larger block skips past smaller ones to its own alignment.
        assert_eq!(next_free(pool, 26, &used), Some(net("10.213.0.64/26")));

        // Unrelated networks, IPv4 elsewhere, do not matter.
        let elsewhere = [net("172.17.0.0/16"), net("192.168.0.0/20")];
        assert_eq!(next_free(pool, 28, &elsewhere), Some(net("10.213.0.0/28")));

        // A wide network over part of the pool is skipped in one step.
        let wide = [net("10.213.0.0/20")];
        assert_eq!(next_free(pool, 28, &wide), Some(net("10.213.16.0/28")));

        // A network covering the whole pool leaves nothing.
        assert_eq!(next_free(pool, 28, &[net("10.0.0.0/8")]), None);
    }

    #[test]
    fn a_full_pool_has_no_block() {
        let pool = net("10.213.0.0/26");
        let used: Vec<_> = (0..4)
            .map(|i| net(&format!("10.213.0.{}/28", i * 16)))
            .collect();
        assert_eq!(next_free(pool, 28, &used), None);
        assert_eq!(next_free(pool, 28, &used[..3]), Some(net("10.213.0.48/28")));
        // Blocks larger than the pool, or too small for any host, are refused.
        assert_eq!(next_free(pool, 24, &[]), None);
        assert_eq!(next_free(pool, 31, &[]), None);
    }

    #[test]
    fn the_default_pool_fits_thousands_of_apps() {
        let pool = net(DEFAULT_POOL);
        let mut used = Vec::new();
        while let Some(block) = next_free(pool, CONTAINER_PREFIX, &used) {
            used.push(block);
        }
        assert_eq!(used.len(), 4096);
        assert_eq!(used.last().unwrap().to_string(), "10.213.255.240/28");
    }

    #[test]
    fn reads_dockers_subnets_and_errors() {
        let used = parse_used(["10.213.0.0/28", "fd00:1::/64", "", "172.18.0.0/16"]);
        assert_eq!(used, vec![net("10.213.0.0/28"), net("172.18.0.0/16")]);
        assert!(is_overlap_error(
            "Error response from daemon: invalid pool request: Pool overlaps with other one on this address space"
        ));
        assert!(!is_overlap_error("network with name x already exists"));
    }

    #[tokio::test]
    async fn retries_a_block_docker_refuses() {
        use std::sync::Mutex;
        let tried = Mutex::new(Vec::new());
        let result = create_with_free_subnet(
            28,
            || async { Ok(vec![net("10.213.0.0/28")]) },
            |block| {
                tried.lock().unwrap().push(block);
                let first = tried.lock().unwrap().len() == 1;
                async move {
                    if first {
                        Err(DriverError::CommandFailed {
                            command: "docker network create".into(),
                            stderr: "Pool overlaps with other one on this address space".into(),
                        })
                    } else {
                        Ok(())
                    }
                }
            },
        )
        .await;
        assert!(result.is_ok());
        assert_eq!(
            *tried.lock().unwrap(),
            vec![Some(net("10.213.0.16/28")), Some(net("10.213.0.32/28"))]
        );
    }

    // @lat: [[gateway#Gateway is the only way in#Many new apps at once]]
    #[tokio::test]
    async fn apps_that_start_together_all_get_a_range() {
        use std::sync::Mutex;
        let networks = Mutex::new(Vec::new());
        let start = || {
            create_with_free_subnet(
                28,
                || async {
                    let used = networks.lock().unwrap().clone();
                    tokio::task::yield_now().await;
                    Ok(used)
                },
                |block| {
                    let networks = &networks;
                    async move {
                        tokio::task::yield_now().await;
                        let block = block.expect("the pool has room");
                        let mut networks = networks.lock().unwrap();
                        if networks.iter().any(|n: &Ipv4Net| n.overlaps(&block)) {
                            return Err(DriverError::CommandFailed {
                                command: "docker network create".into(),
                                stderr: "Pool overlaps with other one on this address space".into(),
                            });
                        }
                        networks.push(block);
                        Ok(())
                    }
                },
            )
        };
        let results = futures_util::future::join_all((0..30).map(|_| start())).await;
        for result in results {
            result.unwrap();
        }
        assert_eq!(networks.lock().unwrap().len(), 30);
    }
}
