//! A renderer's bands on the tables of a file.

use super::settings::tests::{BACKENDS, ROOM, control, layout, plan};
use super::*;
use crate::live_params::{LiveEvaluationMode, PolarEvaluationParams, RendererControl};
use crate::test_support::TempDir;
use std::sync::Arc;

/// The tables of the band `control` builds.
fn built(control: &RendererControl) -> Vec<Vec<f32>> {
    let topology = plan(control, layout(), ROOM)
        .build_band_topology_reusing(None)
        .expect("a band");
    let tables = topology.backend.sampled_tables();
    tables.into_iter().map(<[f32]>::to_vec).collect()
}

/// A file holding `tables` under the settings of the band `control` builds.
fn file(control: &RendererControl, tables: &[Vec<f32>]) -> Arc<TableFile> {
    let dir = TempDir::new("gain-table-file");
    let path = dir.join("room.vbap");
    let settings = settings::of_plan(&plan(control, layout(), ROOM)).expect("settings");
    let steps: Vec<&[f32]> = tables.iter().map(Vec::as_slice).collect();
    let mut contents = GainTables::default();
    contents.add(&settings, &steps).expect("a table");
    std::fs::write(&path, contents.to_bytes().expect("a file")).expect("written");
    Arc::new(TableFile::read(&path).expect("read back"))
}

/// Gains no backend computes, as many as `tables` has: a band holding them
/// has them from the file.
fn marked(tables: &[Vec<f32>]) -> Vec<Vec<f32>> {
    let mark = |step: usize, index: usize| 2.0 + step as f32 + index as f32 / 65536.0;
    tables
        .iter()
        .enumerate()
        .map(|(step, table)| (0..table.len()).map(|index| mark(step, index)).collect())
        .collect()
}

#[test]
fn a_band_takes_the_table_of_its_settings_from_the_file() {
    for backend in BACKENDS {
        for mode in [
            LiveEvaluationMode::PrecomputedCartesian,
            LiveEvaluationMode::PrecomputedPolar,
        ] {
            let control = control(backend);
            {
                let evaluation = &mut control.live.write().evaluation;
                evaluation.mode = mode;
                evaluation.polar = PolarEvaluationParams {
                    azimuth_values: 9,
                    elevation_values: 5,
                    distance_res: 2,
                    distance_max: 1.5,
                };
            }
            let sampled = built(&control);
            let stored = marked(&sampled);
            control.set_table_file(Some(file(&control, &stored)));
            assert!(built(&control) == stored, "{backend} {mode:?}: sampled");

            // Another setting: sampled again.
            control.live.write().distance_diffuse_threshold = 0.4;
            let other = built(&control);
            assert!(other.concat().iter().all(|gain| *gain < 2.0));
            control.live.write().distance_diffuse_threshold = 0.9;
            assert!(built(&control) == stored, "{backend} {mode:?}: not back");

            control.set_table_file(None);
            assert!(built(&control) == sampled, "{backend} {mode:?}: kept");
        }
    }
}

/// The settings are the file's word: a table of another size than they sample
/// is not read, and the band is sampled.
#[test]
fn a_table_of_the_wrong_size_is_sampled_instead() {
    let control = control("vbap");
    let sampled = built(&control);
    assert_eq!(sampled.len(), 2, "two object sizes");
    let mut shorter = marked(&sampled);
    shorter.iter_mut().for_each(|table| {
        table.pop();
    });
    for stored in [shorter, marked(&sampled[..1])] {
        control.set_table_file(Some(file(&control, &stored)));
        assert!(built(&control) == sampled);
    }
}

/// The evaluator indexes its gains unchecked: whoever offers them, only as many
/// as it reads are taken.
#[test]
fn an_evaluator_takes_only_as_many_gains_as_it_reads() {
    use crate::render_backend::{EffectiveEvaluationMode, wrap_prepared_engine_with};
    let control = control("vbap");
    let sampled = built(&control);
    let plan = plan(&control, layout(), ROOM);
    for mode in [
        EffectiveEvaluationMode::PrecomputedCartesian,
        EffectiveEvaluationMode::PrecomputedPolar,
    ] {
        for change in [-1, 1] {
            let offered = |steps: usize, gains: usize| {
                Some(vec![
                    vec![
                        2.0;
                        gains
                            .checked_add_signed(change)
                            .expect("some gains")
                    ];
                    steps
                ])
            };
            let model = plan
                .backend_build
                .build_gain_model()
                .expect("a model")
                .into();
            let engine =
                wrap_prepared_engine_with(model, mode, &plan.evaluation_build_config, &offered)
                    .expect("an engine");
            let taken = engine.sampled_tables();
            assert_eq!(taken.len(), sampled.len());
            assert!(taken.concat().iter().all(|gain| *gain < 2.0), "{mode:?}");
        }
    }
}

/// What was last said of the only band of `file`.
fn said(file: &TableFile) -> String {
    let said = file.said.lock();
    assert_eq!(said.len(), 1);
    said.values().next().cloned().expect("a band")
}

/// A speaker being moved rebuilds every band many times a second, most of them
/// unchanged: what is said of a band is said once, until it is something else.
#[test]
fn what_becomes_of_a_band_is_news_once() {
    let control = control("vbap");
    let file = file(&control, &marked(&built(&control)));
    let news = |band, what| file.is_news(band, what);
    assert!(news("FL FR", "") && news("C", "speakers"));
    for _ in 0..3 {
        assert!(!news("FL FR", "") && !news("C", "speakers"));
    }
    assert!(news("C", "room ratio") && news("C", ""));
    assert!(!news("FL FR", ""));

    // Of a setting that differs, which one: not its value.
    control.set_table_file(Some(Arc::clone(&file)));
    file.said.lock().clear();
    built(&control);
    assert_eq!(said(&file), "");
    let mut reasons = Vec::new();
    for threshold in [0.4, 0.5] {
        control.live.write().distance_diffuse_threshold = threshold;
        built(&control);
        reasons.push(said(&file));
    }
    assert!(!reasons[0].is_empty() && !reasons[0].contains("0.4"));
    assert_eq!(reasons[0], reasons[1]);
}

/// A model built before the plan is not matched with the plan's settings: the
/// parameters may have changed in between.
#[test]
fn a_reused_model_is_sampled() {
    let control = control("vbap");
    let sampled = built(&control);
    let first = plan(&control, layout(), ROOM);
    let before = first.build_band_topology_reusing(None).expect("a band");
    let table_file = file(&control, &marked(&sampled));
    control.set_table_file(Some(Arc::clone(&table_file)));
    let again = plan(&control, layout(), ROOM);
    let reusing = again
        .build_band_topology_reusing(Some(&before))
        .expect("a band");
    assert!(reusing.backend.sampled_tables() == sampled);
    assert!(said(&table_file).contains("already had"));
    let fresh = again.build_band_topology_reusing(None).expect("a band");
    assert!(fresh.backend.sampled_tables() == marked(&sampled));
}

/// The one mode that has no use for the file says so.
#[test]
fn a_realtime_band_is_told_from_one_on_the_file() {
    let control = control("vbap");
    let file = file(&control, &marked(&built(&control)));
    control.set_table_file(Some(Arc::clone(&file)));
    control.live.write().evaluation.mode = LiveEvaluationMode::Realtime;
    assert!(built(&control).is_empty());
    assert!(said(&file).contains("realtime"));
}

#[test]
fn a_mismatch_names_a_few_settings_and_counts_the_others() {
    let named = |name: &str| Difference {
        name: name.to_string(),
        wanted: Some("1".into()),
        stored: Some("2".into()),
    };
    let all: Vec<Difference> = ["a", "b", "c", "d", "e"].map(named).into();
    let text = mismatch(&all);
    assert!(text.contains("c is ") && !text.contains("d is "), "{text}");
    assert!(text.ends_with("and 2 more"), "{text}");
    assert!(!mismatch(&all[..3]).contains("more"));
    assert_eq!(mismatch(&[]), "the file is empty");
}
