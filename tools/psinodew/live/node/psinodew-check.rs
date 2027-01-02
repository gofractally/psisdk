//! Independently check the local producer key and checker hash against
//! genesis. Write no key material other than the already-public claim.
use psibase::{BlockSignatureInfo, ConsensusData, SignedBlock};
use psinode_prover::ProofVerifier;
use std::fs;
fn hex(bytes: impl AsRef<[u8]>) -> String {
    bytes.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}
fn read_block(name: &str) -> SignedBlock {
    let raw = fs::read(name).unwrap();
    let signed = psio::from_pssz::<SignedBlock>(&raw).unwrap();
    assert_eq!(psio::to_pssz(&signed), raw);
    signed
}
fn main() {
    let block = read_block("00000002.pssz");
    let header = &block.block.header;
    assert_eq!(header.blockNum, 2);
    let consensus = header.newConsensus.as_ref().expect("genesis consensus");
    assert!(matches!(consensus.data, ConsensusData::CftConsensus(_)));
    let authority = consensus.data.producers();
    assert_eq!(authority.len(), 1);
    let seat = &authority[0];
    assert_eq!(seat.name, "prod".parse().unwrap());
    assert!(seat.finality.is_none());
    let public = fs::read("producer.spki").unwrap();
    assert_eq!(seat.auth.rawData.to_vec(), public, "wrong boot producer");
    let checker = fs::read("checker.wasm").unwrap();
    let verifier = psibase::sha256(&psibase::compress_code(&checker));
    assert_eq!(verifier, seat.auth.verifier, "wrong checker code");
    let first = psibase::block_id(header);
    let mut previous = first;
    let mut signed_count = 0;
    let mut raw = &fs::read("range.pssz").unwrap()[..];
    for n in 2..=6 {
        let parsed = read_block(&format!("{n:08}.pssz"));
        let unsigned = &parsed.block.header;
        let id = psibase::block_id(unsigned);
        assert_eq!(unsigned.blockNum, n);
        assert_eq!(parsed.signature.len(), if n == 2 { 0 } else { 64 });
        if n > 2 {
            assert_eq!(unsigned.previous, previous);
            psinode_prover::NativeEcdsaVerifier
                .exec_verify_proof(
                    &psibase::sha256(&BlockSignatureInfo::new(&id).data),
                    &seat.auth,
                    &parsed.signature,
                )
                .unwrap();
            signed_count += 1;
        }
        previous = id;
        let len = u32::from_le_bytes(raw[..4].try_into().unwrap()) as usize;
        raw = &raw[4..];
        let (packed, rest) = raw.split_at(len);
        raw = rest;
        let single = fs::read(format!("{n:08}.signed-header")).unwrap();
        assert_eq!(single, packed);
        let sh = psio::from_pssz::<SignedBlock>(packed).unwrap();
        assert_eq!(sh.signature, parsed.signature);
        assert_eq!(psibase::block_id(&sh.block.header), id);
        eprintln!(
            "height {n}, {} signed-header bytes, {} signature bytes, {} transactions, commit {}",
            len,
            sh.signature.len(),
            parsed.block.transactions.len(),
            unsigned.commitNum
        );
    }
    assert_eq!(signed_count, 4);
    assert!(raw.is_empty());
    println!(
        "{}",
        serde_json::json!({
         "chainId":hex(&first),"producer":"prod","consensus":"CFT",
         "policy":hex(&psibase::sha256(&psio::to_pssz(consensus))),
         "blockKeySpki":hex(&public),"verifier":hex(&verifier)
        })
    );
}
