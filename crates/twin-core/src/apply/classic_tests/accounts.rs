//! Settings, data entries, sequence numbers, merges and sponsorships.

use super::*;

fn options(change: impl FnOnce(&mut SetOptionsOp)) -> Operation {
    let mut o = SetOptionsOp {
        inflation_dest: None,
        clear_flags: None,
        set_flags: None,
        master_weight: None,
        low_threshold: None,
        med_threshold: None,
        high_threshold: None,
        home_domain: None,
        signer: None,
    };
    change(&mut o);
    op(OperationBody::SetOptions(o))
}

fn signer(n: u8, weight: u32) -> Option<Signer> {
    Some(Signer {
        key: SignerKey::Ed25519(Uint256(key(n).verifying_key().to_bytes())),
        weight,
    })
}

fn set_data(name: &str, value: Option<&str>) -> Operation {
    op(OperationBody::ManageData(ManageDataOp {
        data_name: String64(name.try_into().unwrap()),
        data_value: value.map(|v| DataValue(v.as_bytes().to_vec().try_into().unwrap())),
    }))
}

fn data_key(n: u8, name: &str) -> LedgerKey {
    LedgerKey::Data(LedgerKeyData {
        account_id: id(n),
        data_name: String64(name.try_into().unwrap()),
    })
}

/// World, where account 1 has no data entry called `name`.
fn without_data(name: &str) -> World {
    let mut world = World::new();
    world.overlay.insert(data_key(1, name), None);
    world
}

fn merge(into: u8) -> Operation {
    op(OperationBody::AccountMerge(muxed(into)))
}

fn merged(r: AccountMergeResult) -> OperationResult {
    OperationResult::OpInner(OperationResultTr::AccountMerge(r))
}

fn begin(sponsored: u8) -> Operation {
    op(OperationBody::BeginSponsoringFutureReserves(
        BeginSponsoringFutureReservesOp {
            sponsored_id: id(sponsored),
        },
    ))
}

fn end() -> Operation {
    op(OperationBody::EndSponsoringFutureReserves)
}

/// How many reserves an account pays for others, and others for it.
fn sponsorships(a: &AccountEntry) -> (u32, u32) {
    match &a.ext {
        AccountEntryExt::V1(AccountEntryExtensionV1 {
            ext: AccountEntryExtensionV1Ext::V2(v2),
            ..
        }) => (v2.num_sponsoring, v2.num_sponsored),
        _ => (0, 0),
    }
}

#[test]
fn set_options_changes_signers_and_thresholds() {
    let world = World::new();
    let ops = vec![
        options(|o| o.signer = signer(5, 2)),
        options(|o| o.signer = signer(4, 1)),
        options(|o| {
            o.master_weight = Some(3);
            o.low_threshold = Some(1);
            o.med_threshold = Some(2);
            o.high_threshold = Some(3);
            o.home_domain = Some(String32("example.com".try_into().unwrap()));
        }),
        options(|o| o.signer = signer(5, 1)),
        options(|o| o.signer = signer(4, 0)),
    ];
    let out = run(&world, signed(tx(1, ops), &[1]));
    assert!(out.closed().record.successful, "{:?}", out.result());
    let a = out.account(1);
    assert_eq!(a.thresholds, Thresholds([3, 1, 2, 3]));
    assert_eq!(a.home_domain.to_string(), "example.com");
    assert_eq!(a.signers.to_vec(), vec![signer(5, 1).unwrap()]);
    assert_eq!(a.num_sub_entries, 1);
    assert!(out.events().is_empty());
}

#[test]
fn only_the_high_threshold_changes_who_controls_an_account() {
    let mut world = World::new();
    world.edit_account(1, |a| a.thresholds = Thresholds([2, 1, 2, 3]));
    let domain = options(|o| o.home_domain = Some(String32("a.b".try_into().unwrap())));
    let out = run(&world, signed(tx(1, vec![domain]), &[1]));
    assert!(out.closed().record.successful);
    for needs_high in [options(|o| o.signer = signer(5, 1)), merge(2)] {
        let out = run(&world, signed(tx(1, vec![needs_high]), &[1]));
        assert!(matches!(out, Out::Rejected(_)));
        assert_eq!(out.ops(), vec![OperationResult::OpBadAuth]);
    }
}

#[test]
fn bad_options_are_refused_before_they_cost_anything() {
    use SetOptionsResult as R;
    for (bad, expected) in [
        (options(|o| o.set_flags = Some(0x10)), R::UnknownFlag),
        (
            options(|o| (o.set_flags, o.clear_flags) = (Some(1), Some(1))),
            R::BadFlags,
        ),
        (
            options(|o| o.high_threshold = Some(256)),
            R::ThresholdOutOfRange,
        ),
        (options(|o| o.signer = signer(1, 1)), R::BadSigner),
    ] {
        let out = run(&World::new(), signed(tx(1, vec![bad]), &[1]));
        assert!(matches!(out, Out::Rejected(_)));
        let expected = OperationResultTr::SetOptions(expected);
        assert_eq!(out.ops(), vec![OperationResult::OpInner(expected)]);
    }
}

#[test]
fn data_entries_are_set_changed_and_deleted() {
    let world = without_data("k");
    let out = run(
        &world,
        signed(
            tx(1, vec![set_data("k", Some("a")), set_data("k", Some("b"))]),
            &[1],
        ),
    );
    assert_eq!(out.account(1).num_sub_entries, 1);
    let Some(Some(entry)) = out.written(&data_key(1, "k")) else {
        panic!("no data entry")
    };
    assert!(matches!(entry.data, LedgerEntryData::Data(d) if d.data_value.0.as_slice() == b"b"));

    let ops = vec![set_data("k", Some("a")), set_data("k", None)];
    let out = run(&world, signed(tx(1, ops), &[1]));
    assert_eq!(out.account(1).num_sub_entries, 0);
    assert_eq!(out.written(&data_key(1, "k")), Some(None));

    let out = run(&world, signed(tx(1, vec![set_data("k", None)]), &[1]));
    let missing = OperationResultTr::ManageData(ManageDataResult::NameNotFound);
    assert_eq!(out.ops(), vec![OperationResult::OpInner(missing)]);
}

#[test]
fn a_sequence_number_only_goes_up() {
    for (to, expected) in [(SEQ + 50, SEQ + 50), (5, SEQ + 1)] {
        let bump = op(OperationBody::BumpSequence(BumpSequenceOp {
            bump_to: SequenceNumber(to),
        }));
        let out = run(&World::new(), signed(tx(1, vec![bump]), &[1]));
        assert_eq!(out.account(1).seq_num, SequenceNumber(expected));
    }
}

#[test]
fn a_merge_moves_everything_and_deletes_the_account() {
    let mut world = World::new();
    let out = run(&world, signed(tx(1, vec![merge(2)]), &[1]));
    let balance = 100 * XLM - 100;
    assert_eq!(
        out.ops(),
        vec![merged(AccountMergeResult::Success(balance))]
    );
    assert_eq!(out.written(&account_key(&id(1))), Some(None));
    assert_eq!(out.account(2).balance, 100 * XLM + balance);
    assert_eq!(topics(&out.events()[0])[0], sym("transfer"));

    let out = run(&world, signed(tx(1, vec![merge(4)]), &[1]));
    assert_eq!(out.ops(), vec![merged(AccountMergeResult::NoAccount)]);
    world.set_line(line(1, &usd(), 0, XLM, 1));
    world.edit_account(1, |a| a.num_sub_entries = 1);
    let out = run(&world, signed(tx(1, vec![merge(2)]), &[1]));
    assert_eq!(out.ops(), vec![merged(AccountMergeResult::HasSubEntries)]);
}

/// Twin raises the sequence numbers of the accounts it copies, far above the
/// most a merge allows. The limit is for the number the network knows.
#[test]
fn a_copied_account_merges_if_it_could_on_the_network() {
    use crate::state::SEQUENCE_OFFSET;
    let merging = |sequence: i64| {
        let mut world = World::new();
        world.offset = SEQUENCE_OFFSET;
        let mut copied = account(1, 100 * XLM);
        copied.seq_num.0 = sequence;
        world.network = vec![LedgerEntry {
            last_modified_ledger_seq: 900,
            data: LedgerEntryData::Account(copied.clone()),
            ext: LedgerEntryExt::V0,
        }];
        copied.seq_num.0 += SEQUENCE_OFFSET;
        let mut t = tx(1, vec![merge(2)]);
        t.seq_num.0 = copied.seq_num.0 + 1;
        world.set_account(copied);
        run(&world, signed(t, &[1])).ops()
    };
    let balance = 100 * XLM - 100;
    assert_eq!(merging(SEQ), [merged(AccountMergeResult::Success(balance))]);
    let next_ledger = i64::from(LEDGER + 1) << 32;
    assert_eq!(
        merging(next_ledger - 1),
        [merged(AccountMergeResult::SeqnumTooFar)]
    );
}

#[test]
fn a_sponsor_pays_the_reserves_of_what_is_created_meanwhile() {
    let world = without_data("k");
    let ops = vec![
        begin(4),
        create(4, 0),
        from(4, end()),
        from(2, begin(1)),
        set_data("k", Some("v")),
        end(),
    ];
    let out = run(&world, signed(tx(1, ops), &[1, 2, 4]));
    assert!(out.closed().record.successful, "{:?}", out.result());
    // An account is two reserves, a data entry one.
    assert_eq!(sponsorships(&out.account(4)), (0, 2));
    assert_eq!(sponsorships(&out.account(1)), (2, 1));
    assert_eq!(sponsorships(&out.account(2)), (1, 0));
    assert_eq!(out.account(4).balance, 0);
    let sponsor = |key: &LedgerKey| match out.written(key).flatten().unwrap().ext {
        LedgerEntryExt::V1(v1) => v1.sponsoring_id.0,
        LedgerEntryExt::V0 => None,
    };
    assert_eq!(sponsor(&account_key(&id(4))), Some(id(1)));
    assert_eq!(sponsor(&data_key(1, "k")), Some(id(2)));

    // The sponsor hands the reserve back to its owner.
    let revoke = op(OperationBody::RevokeSponsorship(
        RevokeSponsorshipOp::LedgerEntry(data_key(1, "k")),
    ));
    let out = run(&world.after(&out), signed(tx(2, vec![revoke]), &[2]));
    assert!(out.closed().record.successful, "{:?}", out.result());
    assert_eq!(sponsorships(&out.account(1)), (2, 0));
    assert_eq!(sponsorships(&out.account(2)), (0, 0));
}

#[test]
fn a_sponsorship_must_end_in_its_own_transaction() {
    let out = run(&World::new(), signed(tx(1, vec![begin(2)]), &[1]));
    assert_eq!(
        out.result().result,
        TransactionResultResult::TxBadSponsorship
    );
    assert!(out.meta().operations.is_empty());
    let out = run(&World::new(), signed(tx(1, vec![end()]), &[1]));
    let not = OperationResultTr::EndSponsoringFutureReserves(
        EndSponsoringFutureReservesResult::NotSponsored,
    );
    assert_eq!(out.ops(), vec![OperationResult::OpInner(not)]);
}

/// A signer that stands for one transaction goes when that transaction runs,
/// and so does the reserve another account paid for it.
#[test]
fn a_used_one_time_signer_releases_its_sponsor() {
    let mut world = World::new();
    let t = tx(2, vec![pay(1, Asset::Native, 5)]);
    let unsigned = signed(t, &[]);
    let frame = Frame::new(unsigned.clone(), NETWORK).unwrap();
    world.edit_account(2, |a| {
        a.signers = vec![Signer {
            key: SignerKey::PreAuthTx(Uint256(frame.hash)),
            weight: 1,
        }]
        .try_into()
        .unwrap();
        a.num_sub_entries += 1;
        let v2 = classic::entries::extension_v2_mut(a);
        v2.num_sponsored = 1;
        v2.signer_sponsoring_i_ds = vec![SponsorshipDescriptor(Some(id(1)))].try_into().unwrap();
    });
    world.edit_account(1, |a| {
        classic::entries::extension_v2_mut(a).num_sponsoring = 1;
    });
    let out = run(&world, unsigned);
    assert_eq!(out.ops(), vec![pr(PaymentResult::Success)]);
    let after = out.account(2);
    assert!(after.signers.is_empty());
    assert_eq!(after.num_sub_entries, 0);
    assert_eq!(sponsorships(&after), (0, 0));
    assert_eq!(sponsorships(&out.account(1)), (0, 0));
    // Each account it changed is recorded once.
    assert_eq!(out.meta().tx_changes_before.len(), 4);
}
