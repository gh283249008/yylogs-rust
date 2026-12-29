//! Opt-in, read-only comparison on an existing raw package. Nothing from the
//! input is used to build the executable or printed in the test log.
use super::*;
use std::cell::RefCell;
use std::time::Instant;

#[derive(Default)]
struct Trace {
    rolling: bool,
    hashes: Vec<[u8; 32]>,
    micros: u128,
    accepted: u64,
    deferred: u64,
    gaps: u64,
    ended: u64,
    max_hits: usize,
}
thread_local! {
    static TRACE: RefCell<Option<Trace>> = const { RefCell::new(None) };
}

pub(super) fn inspect(
    s: &mut SimpleRdpsStream,
    bundle: &RdpsRuleBundle,
    baseline: &ActiveBaselineProfile,
    engine: &PersonalBuffEngine,
) {
    TRACE.with(|cell| {
        let mut active = cell.borrow_mut();
        let Some(trace) = active.as_mut() else { return };
        // Only select the incremental reducer. The input is still an archive
        // and uses the same accepted statistics and clocks for both passes.
        let mode = trace
            .rolling
            .then(|| std::mem::replace(&mut s.mode, "live".into()));
        let start = Instant::now();
        let mut result = s.snapshot(bundle, baseline, engine);
        trace.micros += start.elapsed().as_micros();
        if let Some(previous) = mode {
            result.mode.clone_from(&previous);
            s.mode = previous;
        }
        trace.accepted += u64::from(result.status == "estimated");
        trace.deferred += u64::from(result.deferred_hits > 0);
        trace.gaps += u64::from(!result.gap_seconds.is_empty());
        trace.ended += u64::from(s.current.as_ref().is_some_and(|c| c.end_ms.is_some()));
        trace.max_hits = trace.max_hits.max(result.hits);
        // Canonical JSON orders object keys including encounter_schools.
        let val = json!([
            result,
            result
                .gap_seconds
                .iter()
                .map(|g| &g.source_allocation)
                .collect::<Vec<_>>()
        ]);
        trace
            .hashes
            .push(Sha256::digest(serde_json::to_vec(&val).unwrap()).into());
    });
}

#[test]
#[ignore = "requires YYSLS_ROLLING_PACKAGE and YYSLS_RESOURCES_ROOT"]
fn saved_counter_series() -> Result<()> {
    let root = std::env::var_os("YYSLS_RESOURCES_ROOT").expect("missing test rules");
    let path = std::env::var_os("YYSLS_ROLLING_PACKAGE").expect("missing input");
    let cfg = yysls_config::AppConfigBundle::load(Path::new(&root))?;
    let ctx = PreparserContext {
        published_at: crate::now_iso(),
        schemas: &cfg.schema_profiles,
        scoped: &cfg.scoped_catalog,
        display_names: &cfg.encounter_display_names,
        activity_lead_ins: &cfg.activity_lead_ins,
        rdps_legacy: &cfg.rdps_legacy,
        rdps_v49: &cfg.rdps_v49,
        baseline: &cfg.baseline,
        limits: UploadFormatLimits::from(&cfg.upload_format),
    };
    let run = |rolling| -> Result<Trace> {
        let mut reader = SourceReader::open(Path::new(&path), false, ctx.limits.clone())?;
        anyhow::ensure!(!reader.is_parsed(), "expected raw input");
        let mut ids = challenge_buff_ids(ctx.rdps_legacy);
        ids.extend(challenge_buff_ids(ctx.rdps_v49));
        let inspected =
            inspect_reader_battles(&mut reader, ctx.schemas, ctx.scoped, ctx.display_names, &ids)?;
        TRACE.with(|t| {
            t.replace(Some(Trace {
                rolling,
                ..Default::default()
            }))
        });
        let _ = compute_historical_attribution(&mut reader, &inspected.loaded, &ctx);
        let trace = TRACE.with(|t| t.take().unwrap());
        anyhow::ensure!(
            trace.accepted > trace.ended && trace.max_hits > 0,
            "need a raw package eligible for historical re-evaluation"
        );
        Ok(trace)
    };
    let full = run(false)?;
    let live = run(true)?;
    assert_eq!(full.hashes.len(), live.hashes.len());
    for (i, (a, b)) in full.hashes.iter().zip(&live.hashes).enumerate() {
        assert_eq!(a, b, "attribution differs at counter {i}");
    }
    let mut sha = Sha256::new();
    for h in &full.hashes {
        sha.update(h);
    }
    println!(
        "saved_counter_result {}",
        json!({
            "rows":full.hashes.len(),"estimated":full.accepted,"deferredRows":full.deferred,
            "gapRows":full.gaps,"afterEnd":full.ended,"maxHits":full.max_hits,
            "fullUs":full.micros,"rollingUs":live.micros,"digest":hex::encode(sha.finalize())
        })
    );
    Ok(())
}
