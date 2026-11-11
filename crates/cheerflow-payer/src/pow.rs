//! Proof of work on a request's wrap (`cheerflow-spa.md` §3.5 step 3): a
//! NIP-13 `nonce` tag on the wrap, which keeps `created_at` current while
//! it is mined. The page mines in Web Workers (`nostr-pow-worker`);
//! native code mines with [`BlockingMiner`].

use std::future::Future;

use cheerflow_proto::wrap::UnsignedWrap;
use nostr::event::{Tag, Tags, UnsignedEvent};
use nostr::types::Timestamp;

use crate::clock::Clock;

/// Something that mines an event to a difficulty.
pub trait Miner {
    /// Mines `event` to `bits`, keeping `created_at` at the miner's clock
    /// corrected by `clock`. Any nonce tag is replaced.
    fn mine(
        &mut self,
        event: nostr_pow::UnsignedEvent,
        bits: u8,
        clock: Clock,
    ) -> impl Future<Output = Result<nostr_pow::UnsignedEvent, String>>;
}

/// Mines `wrap` to `bits`: adds its nonce tag and updates its `created_at`.
pub async fn mine_wrap(
    mut wrap: UnsignedWrap,
    bits: u8,
    clock: Clock,
    miner: &mut impl Miner,
) -> Result<UnsignedWrap, String> {
    let event = &wrap.event;
    let template = nostr_pow::UnsignedEvent {
        pubkey: event.pubkey.to_hex(),
        created_at: event.created_at.as_secs(),
        kind: event.kind.as_u16(),
        tags: event
            .tags
            .iter()
            .map(|tag| tag.as_slice().to_vec())
            .collect(),
        content: event.content.clone(),
    };
    let mined = miner.mine(template, bits, clock).await?;
    let tags = mined
        .tags
        .into_iter()
        .map(|tag| Tag::parse(tag).map_err(|error| error.to_string()))
        .collect::<Result<Vec<Tag>, String>>()?;
    let mut event = UnsignedEvent::new(
        wrap.event.pubkey,
        Timestamp::from_secs(mined.created_at),
        wrap.event.kind,
        Tags::from_list(tags),
        mined.content,
    );
    event.ensure_id();
    wrap.event = event;
    Ok(wrap)
}

/// Mines on the calling thread, blocking it: for native code and tests.
#[cfg(not(target_arch = "wasm32"))]
pub struct BlockingMiner;

#[cfg(not(target_arch = "wasm32"))]
impl Miner for BlockingMiner {
    async fn mine(
        &mut self,
        event: nostr_pow::UnsignedEvent,
        bits: u8,
        clock: Clock,
    ) -> Result<nostr_pow::UnsignedEvent, String> {
        let mut job = nostr_pow::Job::new(event, bits, 0..nostr_pow::NONCE_LIMIT);
        loop {
            let local = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|error| error.to_string())?
                .as_secs();
            match job.step(clock.now(local).as_secs(), 100_000) {
                nostr_pow::Step::Found(event) => return Ok(event),
                nostr_pow::Step::Continue => {}
                nostr_pow::Step::Exhausted => return Err("no nonce found".to_owned()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use cheerflow_proto::wrap::{Randomness, seal_and_wrap};
    use nostr::event::{Kind, Tags};

    use super::*;
    use crate::test_keys;

    #[tokio::test]
    async fn mines_a_wrap_that_still_opens() {
        let (payer, service) = (test_keys(1), test_keys(2));
        let rumor = UnsignedEvent::new(
            payer.public_key(),
            Timestamp::now(),
            Kind::from_u16(2842),
            Tags::new(),
            "gm",
        );
        let now = Timestamp::now();
        let wrap = seal_and_wrap(
            &payer,
            rumor,
            service.public_key(),
            now,
            &Randomness::generate(),
        )
        .unwrap();
        let wrap = mine_wrap(wrap, 8, Clock::default(), &mut BlockingMiner)
            .await
            .unwrap();
        let event = wrap.sign(&[7; 32]);
        event.verify().unwrap();
        assert!(nostr_pow::leading_zero_bits(&event.id.to_bytes()) >= 8);
        let nonce = event
            .tags
            .iter()
            .find(|tag| tag.as_slice()[0] == "nonce")
            .unwrap();
        assert_eq!(nonce.as_slice()[2], "8");
        let opened = cheerflow_proto::wrap::open(&service, &event).unwrap();
        assert_eq!(opened.rumor.content, "gm");
    }
}
