// Polymarket Protocol V2 order signing: position IDs with bits 40..=103 clear sign for
// Exchange V3 (domain version "3") for every signature type; CTF token IDs keep the V2
// exchange and domain version "2". Deposit-wallet (Poly1271) golden bytes were reproduced
// offline with @polymarket/client 0.11.0.
#![cfg(feature = "clob")]
use std::borrow::Cow;

use alloy::dyn_abi::Eip712Domain;
use alloy::primitives::{B256, U256};
use alloy::signers::Signer as _;
use alloy::signers::local::PrivateKeySigner;
use alloy::sol_types::SolStruct as _;
use httpmock::MockServer;
use polymarket_client_sdk_v2::auth::Credentials;
use polymarket_client_sdk_v2::auth::Normal;
use polymarket_client_sdk_v2::auth::state::Authenticated;
use polymarket_client_sdk_v2::clob::types::{
    OrderPayload, OrderType, OrderV1, OrderV2, Side, SignableOrder, SignatureType,
};
use polymarket_client_sdk_v2::clob::{Client, Config};
use polymarket_client_sdk_v2::types::address;
use polymarket_client_sdk_v2::{EXCHANGE_V3, POLYGON, is_v2_position_id};
use serde_json::json;

// A CTF-shaped token ID (bit 40 set) and a V2 position ID (bits 40..=103 clear).
const CTF_TOKEN_ID: u64 = 1_099_511_628_775;
const V2_POSITION_ID: u64 = 999;

const EXPECTED_OWNER_STANDARD: &str = concat!(
    "0xd6bfe1d12864a3b68990de5294866c23a8a825f97d5674ff877d96472f12a5",
    "dc3cd2c5be1b52b446c937a32e3cbba5db27795878c13619f62cbb89eb6154cd",
    "bf1c3264e159346253e26a64e00b69032db0e7d32f94628de3e6eecb50304d7a",
    "f3d22a6f96313ab69e5f596dd941f9a08ba7489110416378bd44b3a47c42e54c",
    "92954f726465722875696e743235362073616c742c61646472657373206d616b",
    "65722c61646472657373207369676e65722c75696e7432353620746f6b656e49",
    "642c75696e74323536206d616b6572416d6f756e742c75696e74323536207461",
    "6b6572416d6f756e742c75696e743820736964652c75696e7438207369676e61",
    "74757265547970652c75696e743235362074696d657374616d702c6279746573",
    "3332206d657461646174612c62797465733332206275696c6465722900ba",
);

const EXPECTED_OWNER_NEG_RISK: &str = concat!(
    "0xe2a3528c00b39ad6c35f08faefa616d604bffd39dd10a2b21e1fac6e93eca3",
    "e96b7970ca69c67490c6c6fe36320dc467d0ef5fe8fca6802d3936105a8b1e4f",
    "271c9b858f53327b0bd13af8ec14cfb35234fb9eb7b0504d1a4e61f433840d30",
    "e81a2a6f96313ab69e5f596dd941f9a08ba7489110416378bd44b3a47c42e54c",
    "92954f726465722875696e743235362073616c742c61646472657373206d616b",
    "65722c61646472657373207369676e65722c75696e7432353620746f6b656e49",
    "642c75696e74323536206d616b6572416d6f756e742c75696e74323536207461",
    "6b6572416d6f756e742c75696e743820736964652c75696e7438207369676e61",
    "74757265547970652c75696e743235362074696d657374616d702c6279746573",
    "3332206d657461646174612c62797465733332206275696c6465722900ba",
);

const EXPECTED_OWNER_V3: &str = concat!(
    "0x494bf974c1a5895cb53ca44c05aa133b6f02d64e109b3fef5add9a6c904a3c",
    "6430e28dd4bd58000938cade42909ee723d9188f24fd76e363f206eec97f4e3b",
    "3f1b466c63910185bbd55e8679264200c4e0abdcbb0c6264eb3d41d13326022e",
    "095bb14564e278e8c593ad1ff45a84226fbdb40696e5357c766fb6b0affb14cb",
    "fe4b4f726465722875696e743235362073616c742c61646472657373206d616b",
    "65722c61646472657373207369676e65722c75696e7432353620746f6b656e49",
    "642c75696e74323536206d616b6572416d6f756e742c75696e74323536207461",
    "6b6572416d6f756e742c75696e743820736964652c75696e7438207369676e61",
    "74757265547970652c75696e743235362074696d657374616d702c6279746573",
    "3332206d657461646174612c62797465733332206275696c6465722900ba",
);

fn fixed_signer() -> anyhow::Result<PrivateKeySigner> {
    // Public synthetic test scalar, never a credential.
    let mut scalar = [0_u8; 32];
    scalar[31] = 1;
    Ok(PrivateKeySigner::from_bytes(&B256::from(scalar))?.with_chain_id(Some(POLYGON)))
}

fn fixed_order(token_id: u64, signature_type: SignatureType, wallet: bool) -> SignableOrder {
    let maker = if wallet {
        address!("0x1111111111111111111111111111111111111111")
    } else {
        address!("0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf")
    };
    let mut order = OrderV2::default();
    order.salt = U256::from(12_345_u64);
    order.maker = maker;
    order.signer = if signature_type == SignatureType::Poly1271 || !wallet {
        maker
    } else {
        address!("0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf")
    };
    order.tokenId = U256::from(token_id);
    order.makerAmount = U256::from(50_000_000_u64);
    order.takerAmount = U256::from(100_000_000_u64);
    order.side = Side::Buy as u8;
    order.signatureType = signature_type as u8;
    order.timestamp = U256::from(1_700_000_000_000_u64);
    order.metadata = B256::ZERO;
    order.builder = B256::ZERO;
    SignableOrder::builder()
        .payload(OrderPayload::new(order, U256::from(1_700_001_000_u64)))
        .order_type(OrderType::GTD)
        .build()
}

async fn client_for(
    server: &MockServer,
    signer: &PrivateKeySigner,
    signature_type: SignatureType,
) -> anyhow::Result<Client<Authenticated<Normal>>> {
    let mut builder = Client::new(&server.base_url(), Config::default())?
        .authentication_builder(signer)
        .credentials(Credentials::default())
        .signature_type(signature_type);
    if signature_type != SignatureType::Eoa {
        builder = builder.funder(address!("0x1111111111111111111111111111111111111111"));
    }
    Ok(builder.authenticate().await?)
}

async fn sign_deposit_vector(neg_risk: bool, token_id: u64) -> anyhow::Result<String> {
    let server = MockServer::start();
    let signer = fixed_signer()?;
    let client = client_for(&server, &signer, SignatureType::Poly1271).await?;
    let neg_risk_mock = server.mock(|when, then| {
        when.method(httpmock::Method::GET).path("/neg-risk");
        then.status(200).json_body(json!({ "neg_risk": neg_risk }));
    });
    let signed = client
        .sign(
            &signer,
            fixed_order(token_id, SignatureType::Poly1271, true),
        )
        .await?;
    let wire = serde_json::to_value(&signed)?;
    assert_eq!(
        wire["order"]["maker"],
        "0x1111111111111111111111111111111111111111"
    );
    assert_eq!(
        wire["order"]["signer"],
        "0x1111111111111111111111111111111111111111"
    );
    assert_eq!(wire["order"]["signatureType"], 3);
    neg_risk_mock.assert();
    Ok(signed.signature.to_string())
}

#[test]
fn v2_position_id_shape() {
    assert!(is_v2_position_id(U256::ZERO));
    assert!(is_v2_position_id(U256::from(V2_POSITION_ID)));
    assert!(is_v2_position_id(U256::from((1_u64 << 40) - 1)));
    assert!(!is_v2_position_id(U256::from(CTF_TOKEN_ID)));
    assert!(!is_v2_position_id(U256::from(1_u128 << 103)));
    assert!(is_v2_position_id(U256::from(1_u128 << 104)));
}

#[tokio::test]
async fn deposit_wallet_ctf_vectors_match_ts_sdk() -> anyhow::Result<()> {
    assert_eq!(
        sign_deposit_vector(false, CTF_TOKEN_ID).await?,
        EXPECTED_OWNER_STANDARD
    );
    assert_eq!(
        sign_deposit_vector(true, CTF_TOKEN_ID).await?,
        EXPECTED_OWNER_NEG_RISK
    );
    Ok(())
}

#[tokio::test]
async fn deposit_wallet_v3_position_vectors_match_ts_sdk() -> anyhow::Result<()> {
    for neg_risk in [false, true] {
        assert_eq!(
            sign_deposit_vector(neg_risk, V2_POSITION_ID).await?,
            EXPECTED_OWNER_V3
        );
    }
    Ok(())
}

#[tokio::test]
async fn sign_with_neg_risk_skips_the_neg_risk_lookup() -> anyhow::Result<()> {
    let server = MockServer::start();
    let signer = fixed_signer()?;
    let client = client_for(&server, &signer, SignatureType::Poly1271).await?;
    let neg_risk_mock = server.mock(|when, then| {
        when.method(httpmock::Method::GET).path("/neg-risk");
        then.status(500);
    });
    let standard = client
        .sign_with_neg_risk(
            &signer,
            fixed_order(CTF_TOKEN_ID, SignatureType::Poly1271, true),
            false,
        )
        .await?;
    let neg_risk = client
        .sign_with_neg_risk(
            &signer,
            fixed_order(CTF_TOKEN_ID, SignatureType::Poly1271, true),
            true,
        )
        .await?;
    assert_eq!(standard.signature.to_string(), EXPECTED_OWNER_STANDARD);
    assert_eq!(neg_risk.signature.to_string(), EXPECTED_OWNER_NEG_RISK);
    neg_risk_mock.assert_calls(0);
    Ok(())
}

#[tokio::test]
async fn v1_payload_with_v2_position_id_is_rejected_before_signing() -> anyhow::Result<()> {
    for signature_type in [
        SignatureType::Eoa,
        SignatureType::Proxy,
        SignatureType::GnosisSafe,
        SignatureType::Poly1271,
    ] {
        let server = MockServer::start();
        let signer = fixed_signer()?;
        let client = client_for(&server, &signer, signature_type).await?;
        let mut order = OrderV1::default();
        order.tokenId = U256::from(V2_POSITION_ID);
        let signable = SignableOrder::builder()
            .payload(OrderPayload::new_v1(order))
            .order_type(OrderType::GTC)
            .build();
        let error = client
            .sign(&signer, signable)
            .await
            .expect_err("V1 payload rejected");
        assert!(
            error
                .to_string()
                .contains("A V2 position ID requires a V2 order")
        );
    }
    Ok(())
}

/// EOA, Proxy and Safe orders for a V2 position ID sign the plain EIP-712 digest against
/// Exchange V3 with domain version "3"; CTF token IDs keep the V2 exchange and version "2".
#[tokio::test]
async fn ecdsa_signature_types_switch_to_exchange_v3_for_v2_ids() -> anyhow::Result<()> {
    for signature_type in [
        SignatureType::Eoa,
        SignatureType::Proxy,
        SignatureType::GnosisSafe,
    ] {
        for neg_risk in [false, true] {
            for (token_id, expect_v3) in [(V2_POSITION_ID, true), (CTF_TOKEN_ID, false)] {
                let server = MockServer::start();
                let signer = fixed_signer()?;
                let client = client_for(&server, &signer, signature_type).await?;
                let wallet = signature_type != SignatureType::Eoa;
                let signable = fixed_order(token_id, signature_type, wallet);
                let order = signable.v2().order.clone();
                let signed = client
                    .sign_with_neg_risk(&signer, signable, neg_risk)
                    .await?;

                let (version, exchange) = if expect_v3 {
                    ("3", EXCHANGE_V3)
                } else if neg_risk {
                    ("2", address!("0xe2222d279d744050d28e00520010520000310F59"))
                } else {
                    ("2", address!("0xE111180000d2663C0091e4f400237545B87B996B"))
                };
                let domain = Eip712Domain {
                    name: Some(Cow::Borrowed("Polymarket CTF Exchange")),
                    version: Some(Cow::Borrowed(version)),
                    chain_id: Some(U256::from(POLYGON)),
                    verifying_contract: Some(exchange),
                    ..Eip712Domain::default()
                };
                let expected = signer
                    .sign_hash(&order.eip712_signing_hash(&domain))
                    .await?;
                assert_eq!(
                    signed.signature, expected,
                    "{signature_type:?} neg_risk={neg_risk} token={token_id}"
                );
            }
        }
    }
    Ok(())
}
