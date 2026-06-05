// Phase 0 smoke tests for the OTDB + 16-byte UDT fork patches. These
// validate the surface added in this branch:
//
//   * `WriteBatchWithIndex::Put-with-ts` (previously NotSupported)
//   * `OptimisticTransaction::PutWithTimestamp` virtual + override
//   * `OptimisticTransactionDBOptions::enable_udt_validation` C/Rust binding
//   * `Transaction::set_read_timestamp_for_validation_bytes` (Slice overload)
//
// If either test fails, the broader single-node-over-OTDB design is
// invalidated and we stop before writing any enterprise-side code.

mod util;

use std::cmp::Ordering;

use rocksdb::{
    ColumnFamilyDescriptor, OptimisticTransactionDB, OptimisticTransactionDBOptions,
    OptimisticTransactionOptions, Options, ReadOptions, SingleThreaded, WriteOptions, DB,
};
use util::DBPath;

const TS_SIZE: usize = 16;
const KV: &str = "kv";

// Matches `crate::ds::store::rocksdb::compare_fn` in enterprise: user-key
// ascending, then timestamp descending (newest version first).
fn cluster_compare(a: &[u8], b: &[u8]) -> Ordering {
    let a_key = &a[..a.len() - TS_SIZE];
    let b_key = &b[..b.len() - TS_SIZE];
    match a_key.cmp(b_key) {
        Ordering::Equal => {
            let a_ts = &a[a.len() - TS_SIZE..];
            let b_ts = &b[b.len() - TS_SIZE..];
            b_ts.cmp(a_ts)
        }
        other => other,
    }
}

fn cluster_compare_ts(a: &[u8], b: &[u8]) -> Ordering {
    a.cmp(b)
}

fn cluster_compare_without_ts(a: &[u8], a_has_ts: bool, b: &[u8], b_has_ts: bool) -> Ordering {
    let a_key = if a_has_ts { &a[..a.len() - TS_SIZE] } else { a };
    let b_key = if b_has_ts { &b[..b.len() - TS_SIZE] } else { b };
    a_key.cmp(b_key)
}

fn make_kv_cf_opts() -> Options {
    let mut cf_opts = Options::default();
    cf_opts.set_comparator_with_ts(
        "tapir_kv_ts_cmp",
        TS_SIZE,
        Box::new(cluster_compare),
        Box::new(cluster_compare_ts),
        Box::new(cluster_compare_without_ts),
    );
    cf_opts
}

fn open_otdb_with_kv(path: &DBPath) -> OptimisticTransactionDB<SingleThreaded> {
    let mut db_opts = Options::default();
    db_opts.create_if_missing(true);
    db_opts.create_missing_column_families(true);

    let mut occ_opts = OptimisticTransactionDBOptions::default();
    occ_opts.set_enable_udt_validation(false);

    let cfs = vec![ColumnFamilyDescriptor::new(KV, make_kv_cf_opts())];

    OptimisticTransactionDB::open_cf_descriptors_with_options(&db_opts, &occ_opts, path, cfs)
        .expect("open OTDB with 16-byte UDT")
}

#[test]
fn otdb_16byte_udt_roundtrip() {
    let path = DBPath::new("_rust_rocksdb_otdb_16byte_udt_roundtrip");
    let db = open_otdb_with_kv(&path);
    let kv = db.cf_handle(KV).expect("kv CF");

    let ts_a: [u8; TS_SIZE] = [
        0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22,
        0x22,
    ];
    let ts_b: [u8; TS_SIZE] = [
        0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33,
        0x33,
    ];

    {
        let txn = db.transaction();
        txn.put_cf_with_ts(&kv, b"k1", ts_a, b"v_a")
            .expect("put_cf_with_ts ts_a");
        txn.set_read_timestamp_for_validation_bytes(ts_a);
        txn.commit().expect("commit ts_a");
    }

    let mut readopts = ReadOptions::default();
    readopts.set_timestamp(ts_a.to_vec());
    let value_a = db.get_cf_opt(&kv, b"k1", &readopts).expect("read at ts_a");
    assert_eq!(value_a.as_deref(), Some(&b"v_a"[..]));

    {
        let txn = db.transaction();
        txn.put_cf_with_ts(&kv, b"k1", ts_b, b"v_b")
            .expect("put_cf_with_ts ts_b");
        txn.set_read_timestamp_for_validation_bytes(ts_b);
        txn.commit().expect("commit ts_b");
    }

    // Newer timestamp returns the newer write.
    let mut readopts_b = ReadOptions::default();
    readopts_b.set_timestamp(ts_b.to_vec());
    let value_b = db
        .get_cf_opt(&kv, b"k1", &readopts_b)
        .expect("read at ts_b");
    assert_eq!(value_b.as_deref(), Some(&b"v_b"[..]));

    // Older timestamp still returns the older write — MVCC semantics
    // intact across the fork patch.
    let value_a_again = db
        .get_cf_opt(&kv, b"k1", &readopts)
        .expect("read at ts_a after ts_b commit");
    assert_eq!(value_a_again.as_deref(), Some(&b"v_a"[..]));
}

#[test]
fn otdb_16byte_udt_occ_seqno_conflict() {
    let path = DBPath::new("_rust_rocksdb_otdb_16byte_udt_occ_seqno_conflict");
    let db = open_otdb_with_kv(&path);
    let kv = db.cf_handle(KV).expect("kv CF");

    let ts1: [u8; TS_SIZE] = [0x01; TS_SIZE];
    let ts2: [u8; TS_SIZE] = [0x02; TS_SIZE];
    let ts3: [u8; TS_SIZE] = [0x03; TS_SIZE];

    {
        let txn = db.transaction();
        txn.put_cf_with_ts(&kv, b"k", ts1, b"v0").unwrap();
        txn.set_read_timestamp_for_validation_bytes(ts1);
        txn.commit().unwrap();
    }

    // Start snapshot-pinned txn A, then have B commit a conflicting write
    // before A commits. With enable_udt_validation=false the UDT-aware
    // comparison is skipped, but seqno OCC must still fire.
    let mut tx_opts_a = OptimisticTransactionOptions::default();
    tx_opts_a.set_snapshot(true);
    let txn_a = db.transaction_opt(&WriteOptions::default(), &tx_opts_a);

    let mut readopts_a = ReadOptions::default();
    readopts_a.set_timestamp(ts1.to_vec());
    let _ = txn_a
        .get_for_update_cf_opt(&kv, b"k", true, &readopts_a)
        .unwrap();

    {
        let txn_b = db.transaction();
        txn_b.put_cf_with_ts(&kv, b"k", ts2, b"v_b").unwrap();
        txn_b.set_read_timestamp_for_validation_bytes(ts2);
        txn_b.commit().unwrap();
    }

    txn_a.put_cf_with_ts(&kv, b"k", ts3, b"v_a").unwrap();
    txn_a.set_read_timestamp_for_validation_bytes(ts3);
    let result = txn_a.commit();
    assert!(
        result.is_err(),
        "expected commit to fail with Busy after concurrent write"
    );
}

// Load-bearing for the ds-single → cluster migration story: the
// enterprise's single-node mode writes via OTDB while cluster mode opens
// the same directory via regular `rocksdb::DB`. The on-disk format MUST
// be byte-compatible across the variants. OTDB's `Open` delegates to
// `DB::Open` upstream so this is expected to hold, but no upstream test
// exercises the round-trip, so we pin it here.
#[test]
fn otdb_write_then_reopen_as_regular_db() {
    let path = DBPath::new("_rust_rocksdb_otdb_write_then_reopen_as_regular_db");

    let ts_a: [u8; TS_SIZE] = [
        0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22,
        0x22,
    ];

    // Phase 1: write via OTDB, then drop to release the directory lock.
    {
        let db = open_otdb_with_kv(&path);
        let kv = db.cf_handle(KV).expect("kv CF");
        let txn = db.transaction();
        txn.put_cf_with_ts(&kv, b"k1", ts_a, b"v_a")
            .expect("put_cf_with_ts ts_a");
        txn.set_read_timestamp_for_validation_bytes(ts_a);
        txn.commit().expect("commit ts_a");
    }

    // Phase 2: reopen with REGULAR `rocksdb::DB`, same kv-CF descriptor.
    // `DB::open_cf_descriptors` is what enterprise's cluster mode uses
    // at `ds/store/rocksdb.rs:280`.
    let mut db_opts = Options::default();
    db_opts.create_if_missing(false);
    let cfs = vec![ColumnFamilyDescriptor::new(KV, make_kv_cf_opts())];
    let db = DB::open_cf_descriptors(&db_opts, &path, cfs)
        .expect("reopen OTDB-written directory as regular DB");
    let kv = db.cf_handle(KV).expect("kv CF");

    let mut readopts = ReadOptions::default();
    readopts.set_timestamp(ts_a.to_vec());
    let value = db
        .get_cf_opt(&kv, b"k1", &readopts)
        .expect("read at ts_a via regular DB");
    assert_eq!(
        value.as_deref(),
        Some(&b"v_a"[..]),
        "OTDB-written UDT value should be readable via regular DB at the same ts"
    );
}
