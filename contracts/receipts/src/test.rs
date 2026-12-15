extern crate std;

use super::*;
use soroban_sdk::testutils::{Address as _, Events, Ledger, MockAuth, MockAuthInvoke};
use soroban_sdk::{Event, IntoVal};

fn receipt(env: &Env) -> Receipt {
    Receipt {
        bundle: String::from_str(env, "https://example.com/bundle.json"),
        fork_ledger: 66_000_000,
        results: BytesN::from_array(env, &[3; 32]),
        state: BytesN::from_array(env, &[1; 32]),
        transactions: BytesN::from_array(env, &[2; 32]),
        twin_version: String::from_str(env, "0.1.0"),
    }
}

fn setup() -> (Env, ReceiptsClient<'static>) {
    let env = Env::default();
    env.ledger().set_sequence_number(1_000);
    let client = ReceiptsClient::new(&env, &env.register(Receipts, ()));
    (env, client)
}

#[test]
fn stores_receipts_and_counts_them() {
    let (env, client) = setup();
    env.mock_all_auths();
    let poster = Address::generate(&env);
    assert_eq!((client.count(), client.get(&1)), (0, None));

    let first = receipt(&env);
    assert_eq!(client.post(&poster, &first), 1);
    assert_eq!(
        env.events().all().filter_by_contract(&client.address),
        std::vec![ReceiptPosted {
            id: 1,
            poster: poster.clone(),
            receipt: first.clone(),
        }
        .to_xdr(&env, &client.address)]
    );
    let second = Receipt {
        fork_ledger: 1,
        ..first.clone()
    };
    assert_eq!(client.post(&poster, &second), 2);

    assert_eq!(client.count(), 2);
    let stored = |receipt| {
        Some(Posted {
            ledger: 1_000,
            poster: poster.clone(),
            receipt,
        })
    };
    assert_eq!(client.get(&1), stored(first));
    assert_eq!(client.get(&2), stored(second));
    assert_eq!(client.get(&3), None);
}

#[test]
fn needs_the_posters_authorization() {
    let (env, client) = setup();
    let (poster, other) = (Address::generate(&env), Address::generate(&env));
    let receipt = receipt(&env);
    assert!(client.try_post(&poster, &receipt).is_err());

    let args = (other.clone(), receipt.clone()).into_val(&env);
    let invoke = MockAuthInvoke {
        contract: &client.address,
        fn_name: "post",
        args,
        sub_invokes: &[],
    };
    let auths = [MockAuth {
        address: &other,
        invoke: &invoke,
    }];
    let signed = client.mock_auths(&auths);
    assert!(signed.try_post(&poster, &receipt).is_err());
    assert_eq!(client.count(), 0);
    assert_eq!(signed.post(&other, &receipt), 1);
}

#[test]
fn refuses_empty_and_oversized_text() {
    let (env, client) = setup();
    env.mock_all_auths();
    let poster = Address::generate(&env);
    let text = |n: usize| String::from_str(&env, &"a".repeat(n));
    let post = |bundle, twin_version| {
        client.try_post(
            &poster,
            &Receipt {
                bundle: text(bundle),
                twin_version: text(twin_version),
                ..receipt(&env)
            },
        )
    };
    assert_eq!(post(0, 5), Err(Ok(Error::BadText)));
    assert_eq!(post(257, 5), Err(Ok(Error::BadText)));
    assert_eq!(post(5, 0), Err(Ok(Error::BadText)));
    assert_eq!(post(5, 33), Err(Ok(Error::BadText)));
    assert_eq!(post(256, 32), Ok(Ok(1)));
}

#[test]
fn keeps_receipts_as_long_as_the_network_allows() {
    let (env, client) = setup();
    env.mock_all_auths();
    client.post(&Address::generate(&env), &receipt(&env));
    let longest = env.storage().max_ttl();
    env.as_contract(&client.address, || {
        use soroban_sdk::testutils::storage::{Instance, Persistent};
        assert_eq!(
            env.storage().persistent().get_ttl(&Key::Receipt(1)),
            longest
        );
        assert_eq!(env.storage().instance().get_ttl(), longest);
    });
}
