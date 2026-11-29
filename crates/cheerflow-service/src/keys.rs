//! Keys derived from the wallet's seed (`cheerflow-wallet.md` §3.1, item
//! 2): the service key, the Streamlabs identifier salt, the backup key and,
//! in the pilot's default mode, the streamer's identity key. The paths are
//! tentative, to revisit before any real funds.

use bitcoin::Network;
use bitcoin::bip32::{ChildNumber, Xpriv};
use bitcoin::hashes::{Hash, sha256};
use nostr::key::{Keys, SecretKey};

/// Cheerflow's purpose level: the first 4 bytes of `SHA-256("cheerflow")`,
/// big-endian, top bit cleared.
pub const PURPOSE: u32 = 151_837_836;

/// The role level under an account.
const SERVICE_ROLE: u32 = 0;
const SALT_ROLE: u32 = 2;
const BACKUP_ROLE: u32 = 3;

/// NIP-06's path prefix: `m/44'/1237'`.
const NIP06_PURPOSE: u32 = 44;
const NIP06_COIN: u32 = 1237;

/// The keys one installation takes from the seed.
#[derive(Clone)]
pub struct Derived {
    /// `m / P' / coin' / account' / 0' / rotation'`.
    pub service: Keys,
    /// The private key at `m / P' / coin' / account' / 2'`, used only as a
    /// salt.
    pub salt: [u8; 32],
    /// The private key at `m / P' / coin' / account' / 3'`, the key backups
    /// are encrypted with ([`crate::backup`]).
    pub backup: [u8; 32],
    /// NIP-06's `m/44'/1237'/account'/0/0`, for a streamer with no Nostr
    /// identity of their own yet.
    pub identity: Keys,
}

/// Derives an installation's keys from `mnemonic` (with no passphrase, as
/// Bark does). `account` is the installation's index and `rotation` the
/// service key's.
pub fn derive(
    mnemonic: &bip39::Mnemonic,
    network: Network,
    account: u32,
    rotation: u32,
) -> anyhow::Result<Derived> {
    let master = Xpriv::new_master(network, &mnemonic.to_seed(""))?;
    let coin = if network == Network::Bitcoin { 0 } else { 1 };
    let base = [hardened(PURPOSE)?, hardened(coin)?, hardened(account)?];
    let at = |path: &[ChildNumber]| -> anyhow::Result<[u8; 32]> {
        let secp = bitcoin::secp256k1::Secp256k1::signing_only();
        Ok(master.derive_priv(&secp, &path)?.private_key.secret_bytes())
    };
    let keys =
        |bytes: [u8; 32]| -> anyhow::Result<Keys> { Ok(Keys::new(SecretKey::from_slice(&bytes)?)) };

    let service = at(&[&base[..], &[hardened(SERVICE_ROLE)?, hardened(rotation)?]].concat())?;
    let salt = at(&[&base[..], &[hardened(SALT_ROLE)?]].concat())?;
    let backup = at(&[&base[..], &[hardened(BACKUP_ROLE)?]].concat())?;
    let identity = at(&[
        hardened(NIP06_PURPOSE)?,
        hardened(NIP06_COIN)?,
        hardened(account)?,
        ChildNumber::from_normal_idx(0)?,
        ChildNumber::from_normal_idx(0)?,
    ])?;
    Ok(Derived {
        service: keys(service)?,
        salt,
        backup,
        identity: keys(identity)?,
    })
}

fn hardened(index: u32) -> anyhow::Result<ChildNumber> {
    Ok(ChildNumber::from_hardened_idx(index)?)
}

/// [`PURPOSE`] from its definition.
pub fn purpose() -> u32 {
    let hash = sha256::Hash::hash(b"cheerflow").to_byte_array();
    u32::from_be_bytes([hash[0], hash[1], hash[2], hash[3]]) & 0x7fff_ffff
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    fn mnemonic(words: &str) -> bip39::Mnemonic {
        bip39::Mnemonic::from_str(words).unwrap()
    }

    #[test]
    fn purpose_is_from_its_definition() {
        assert_eq!(purpose(), PURPOSE);
    }

    /// NIP-06's first test vector.
    #[test]
    fn identity_follows_nip06() {
        let words =
            "leader monkey parrot ring guide accident before fence cannon height naive bean";
        let derived = derive(&mnemonic(words), Network::Signet, 0, 0).unwrap();
        assert_eq!(
            derived.identity.secret_key().to_secret_hex(),
            "7f7ff03d123792d6ac594bfa67bf6d0c0ab55b6b1fdb6249303fe861f1ccba9a"
        );
    }

    #[test]
    fn keys_differ_by_network_account_rotation_and_role() {
        let words = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let m = mnemonic(words);
        let service = |network, account, rotation| {
            derive(&m, network, account, rotation)
                .unwrap()
                .service
                .public_key()
        };
        let signet = service(Network::Signet, 0, 0);
        // Every test network shares coin 1'.
        assert_eq!(signet, service(Network::Regtest, 0, 0));
        assert_ne!(signet, service(Network::Bitcoin, 0, 0));
        assert_ne!(signet, service(Network::Signet, 1, 0));
        assert_ne!(signet, service(Network::Signet, 0, 1));

        let derived = derive(&m, Network::Signet, 0, 0).unwrap();
        assert_ne!(derived.salt, derived.service.secret_key().secret_bytes());
        assert_ne!(derived.backup, derived.salt);
        assert_ne!(derived.backup, derived.service.secret_key().secret_bytes());
        // The salt doesn't depend on the rotation.
        assert_eq!(
            derived.salt,
            derive(&m, Network::Signet, 0, 1).unwrap().salt
        );
        // Nor does the backup key, but the account and network do.
        assert_eq!(
            derived.backup,
            derive(&m, Network::Signet, 0, 1).unwrap().backup
        );
        assert_ne!(
            derived.backup,
            derive(&m, Network::Signet, 1, 0).unwrap().backup
        );
        assert_ne!(
            derived.backup,
            derive(&m, Network::Bitcoin, 0, 0).unwrap().backup
        );
        assert_ne!(derived.identity.public_key(), signet);
    }
}
