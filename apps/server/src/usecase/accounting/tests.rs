use super::key;
use base::{Chain, Network};

#[test]
fn processes_and_releases_share_the_network_key_encoding() {
    let net = |name| Network::new(Chain::new("bitcoin"), name);
    assert_eq!(key(&net("regtest")), 1_039_884_245_889_763_300);
    assert_eq!(key(&net("testnet")), 8_946_337_024_501_135_485);
}
