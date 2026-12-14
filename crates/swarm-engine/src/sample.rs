//! Draw without replacement. The unused prefix of each family/role pool
//! shrinks after each uniform draw. Large pools stay permuted across calls.
use bt_protocol::{AnnounceRequest, AnnounceResponse};
use rand::Rng;

use super::members::{MEDIUM, Members};
use super::storage::Slab;
use super::{Id, MAX_RESPONSE_PEERS, Peer, Swarm};

impl Swarm {
    pub fn sample(
        &mut self,
        peers: &mut Slab<Peer>,
        req: &AnnounceRequest,
        caller: Option<Id>,
        udp: bool,
        result: &mut AnnounceResponse,
    ) {
        let len = self.len();
        // Preserve the historical len-1 ceiling even on a stopped response.
        let wanted =
            req.numwant
                .min(len.saturating_sub(1))
                .min(if udp { 50 } else { MAX_RESPONSE_PEERS });
        if wanted == 0 {
            return;
        }
        if let [a, b] = self.members.all(len)
            && let Some(id) = caller
        {
            let other = peers[if id == *a { *b } else { *a }].endpoint;
            if !udp || other.is_ipv6() == req.ip.is_ipv6() {
                result.peers.reserve_exact(1);
                result.peers.push(other);
            }
            return;
        }
        let mut available = self.counts;
        let mut scratch = [0; MEDIUM * 4];
        let (ids, stride, indexed) = match &mut self.members {
            Members::Large(data) => {
                let cap = data.len() / 7;
                if let Some(id) = caller {
                    let pool = peers[id].pool();
                    available[pool] -= 1;
                    let start = pool * cap;
                    let pos = peers[id].pos;
                    let end = available[pool];
                    data.swap(start + pos as usize, start + end as usize);
                    peers[data[start + pos as usize]].pos = pos;
                    peers[id].pos = end;
                }
                (&mut data[..4 * cap], cap, true)
            }
            small => {
                available = [0; 4];
                for &id in small.all(len) {
                    if Some(id) != caller {
                        let pool = peers[id].pool();
                        scratch[pool * MEDIUM + available[pool] as usize] = id;
                        available[pool] += 1;
                    }
                }
                (&mut scratch[..], MEDIUM, false)
            }
        };
        let mut rng = rand::rng();
        let mut family = usize::from(req.ip.is_ipv6()) * 2;
        let preferred = usize::from(req.left != 0);
        let eligible = if udp {
            available[family] + available[family + 1]
        } else {
            available.iter().sum::<u32>()
        };
        let wanted = wanted.min(eligible as usize);
        result.peers.reserve_exact(wanted);
        for _ in 0..wanted {
            if available[family] == 0 && available[family + 1] == 0 {
                if udp {
                    break;
                }
                family ^= 2;
            }
            let mut pool = family + preferred;
            if available[pool] == 0 || (available[pool ^ 1] != 0 && rng.random_range(0..4) == 0) {
                pool ^= 1;
            }
            if available[pool] == 0 {
                break;
            }
            let pos = rng.random_range(0..available[pool]);
            available[pool] -= 1;
            let end = available[pool];
            let start = pool * stride;
            ids.swap(start + pos as usize, start + end as usize);
            let id = ids[start + end as usize];
            if indexed {
                peers[ids[start + pos as usize]].pos = pos;
                peers[id].pos = end;
            }
            result.peers.push(peers[id].endpoint);
            if !udp {
                family ^= 2;
            }
        }
    }
}
