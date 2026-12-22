//! Experimental second pass for Standard reports containing SwiftF0.
//! Decode from detector frames only. Preserve the original report, raw
//! alternatives and source clock. Never read chart pitches as observations.
use super::{
    ALGORITHM, AnalysisMode, AssemblyKind, Generation, HOP, PitchFrame, PitchSupport, PitchedSpan,
    RATE, Reason, Status, assemble_note_policy, bound_issue_ranges, validate_vocal_frame_evidence,
};
use crate::{vocal_pitch, vocal_pitch_tracking};
use anyhow::{Context, Result, ensure};

const PROFILE: &str = "swift-draft-v1";
const HOP_SECONDS: f64 = HOP as f64 / RATE as f64;

/// Rebuild a separate draft. Timed words are reattached only after all
/// acoustic boundaries have been selected.
pub fn reconstruct(base: &Generation, cancelled: &dyn Fn() -> bool) -> Result<Generation> {
    ensure!(!cancelled(), "Vocal draft cancelled");
    ensure!(
        base.version == 1
            && base.algorithm == ALGORITHM
            && base.policy.analysis_mode == AnalysisMode::Standard,
        "Expected an original Standard vocal report"
    );
    base.policy.validate()?;
    let duration = base.duration_seconds;
    let timing = base.timing.as_ref().context("Missing vocal tempo map")?;
    let evidence = base
        .vocal_pitch
        .as_ref()
        .context("Standard report lacks SwiftF0 frames")?;
    ensure!(
        duration.is_finite()
            && duration > 0.
            && super::digest(&base.audio_sha256)
            && super::digest(&base.vocal_stem_sha256),
        "Invalid vocal source or duration"
    );
    validate_vocal_frame_evidence(
        evidence,
        &base.audio_sha256,
        &base.vocal_stem_sha256,
        duration,
    )?;
    let frames = &base.pitch_frames;
    ensure!(
        !frames.is_empty()
            && frames.len() <= 400_000
            && (frames.len() as f64 * HOP_SECONDS - duration).abs()
                <= HOP_SECONDS + 2. / RATE as f64
            && frames
                .iter()
                .enumerate()
                .all(
                    |(i, f)| (f.time_seconds - i as f64 * HOP_SECONDS).abs() < 1e-8
                        && f.local_rms.is_some_and(|r| r.is_finite() && r >= 0.)
                        && f.rms.is_finite()
                        && f.rms >= 0.
                        && f.clarity.is_finite()
                        && (0. ..=1.).contains(&f.clarity)
                        && f.midi.is_none_or(|v| (35.5..84.5).contains(&v))
                ),
        "Invalid Standard frame clock or missing local energy"
    );
    if let Some(w) = &base.words {
        w.validate()?;
        ensure!(
            w.audio_sha256.eq_ignore_ascii_case(&base.audio_sha256)
                && (w.duration_seconds - duration).abs() <= 1. / 44100.,
            "Word timing belongs to another source"
        );
    }
    let mut out = base.clone();
    out.pitch_frames = decode(frames, evidence, cancelled)?;
    // Rebuild note-specific issues. Preserve the detector and lyric warnings.
    out.issues.retain(|i| {
        !matches!(
            i.reason,
            Reason::MissingLyrics
                | Reason::WordWithoutPitch
                | Reason::PhraseBoundary
                | Reason::CoveragePhraseBoundary
        )
    });
    let notes = assemble_note_policy(
        &out.pitch_frames,
        duration,
        timing,
        out.words.as_ref(),
        &out.policy,
        &mut out.issues,
        AssemblyKind::SwiftDraft,
    )?;
    out.chart = notes.chart;
    out.pitch_candidates = notes.pitch_candidates;
    out.note_evidence = notes.note_evidence;
    if let Some(c) = &mut out.chart {
        c.source = format!("Experimental YACE vocal draft ({PROFILE}), listening review required");
    }
    out.status = if out.chart.is_none() {
        Status::NoVoicedPitch
    } else if out.chart.as_ref().is_some_and(|c| {
        c.notes
            .iter()
            .all(|n| n.lyric == crate::vocals::Syllable::Missing)
    }) {
        Status::NeedsLyrics
    } else {
        Status::ReviewRequired
    };
    bound_issue_ranges(&mut out.issues, duration);
    out.issues
        .sort_by(|a, b| a.start_seconds.total_cmp(&b.start_seconds));
    out.algorithm = format!("{ALGORITHM};{PROFILE}");
    out.warnings.push("Experimental SwiftF0 vocal draft. Sustained backing voices and lead notes can be confused. Review pitches, gaps and syllable boundaries before use.".into());
    ensure!(!cancelled(), "Vocal draft cancelled");
    Ok(out)
}

fn decode(
    frames: &[PitchFrame],
    evidence: &vocal_pitch::Evidence,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<PitchFrame>> {
    // A loudness reference within the active part of the stem keeps long
    // silent intros from lowering the recovery threshold.
    let mut levels: Vec<_> = frames
        .iter()
        .filter(|f| f.local_energy_active == Some(true))
        .filter_map(|f| f.local_rms)
        .collect();
    let q = levels.len() * 9 / 10;
    let floor = if levels.is_empty() {
        f64::INFINITY
    } else {
        *levels.select_nth_unstable_by(q, f64::total_cmp).1 * 0.65
    };
    let model: Vec<_> = frames
        .iter()
        .map(|f| {
            let index = (f.time_seconds * vocal_pitch::RATE as f64 / vocal_pitch::HOP as f64)
                .round() as usize;
            let m = evidence.frames.get(index)?;
            let value = 69. + 12. * (m.frequency_hz? / 440.).log2();
            ((35.5..84.5).contains(&value) && m.confidence >= 0.55)
                .then_some((value, m.confidence as f64))
        })
        .collect();
    let mut out = frames.to_vec();
    for (i, f) in out.iter_mut().enumerate() {
        if i % 1024 == 0 {
            ensure!(!cancelled(), "Vocal draft cancelled");
        }
        if f.local_energy_active != Some(true) || f.local_rms == Some(0.) {
            continue;
        }
        let Some((pitch, confidence)) = model[i] else {
            continue;
        };
        if let Some(dsp) = f.midi {
            // A strong harmonic can fool both period detectors. Use the
            // actual alternate frequency only if it persists across at
            // least eight active DSP hops in this 130 ms neighbourhood.
            let distance = (pitch - dsp).abs();
            let stable_octave = (distance - 12.).abs() < 0.8
                && (i.saturating_sub(6)..(i + 7).min(frames.len()))
                    .filter(|&j| {
                        frames[j].local_energy_active == Some(true)
                            && model[j]
                                .is_some_and(|(m, score)| score >= 0.8 && (m - pitch).abs() < 0.8)
                    })
                    .count()
                    >= 8;
            if confidence >= 0.8 && (distance < 1.5 || stable_octave) {
                f.midi = Some(pitch);
            }
            continue;
        }
        // Read only the original observations. A recovered frame must
        // never provide the independent support for its neighbour.
        let mut votes = 0;
        let (mut strength, mut energy) = (0., 0.);
        let mut anchored = false;
        for j in i.saturating_sub(5)..(i + 6).min(frames.len()) {
            let raw = &frames[j];
            anchored |= raw.midi.is_some_and(|m| (m - pitch).abs() < 0.75)
                || [raw.yin_midi, raw.mcleod_midi]
                    .into_iter()
                    .flatten()
                    .any(|m| (m - pitch).abs() < 0.65);
            if raw.local_energy_active == Some(true)
                && let Some((other, score)) = model[j]
                && (other - pitch).abs() <= 0.8
            {
                votes += 1;
                strength += score;
                energy += raw.local_rms.unwrap_or_default().powi(2);
            }
        }
        if votes >= 5
            && energy > 0.
            && energy >= votes as f64 * floor * floor
            && (anchored || strength >= 0.8 * votes as f64)
        {
            f.midi = Some(pitch);
        }
    }
    vocal_pitch_tracking::note_path(&mut out, 6., cancelled)?;
    trim_edges(&mut out);
    for f in &mut out {
        if f.midi.is_some() {
            f.support = PitchSupport::ContourPath;
            f.clarity = f.clarity.min(0.59);
        }
    }
    Ok(out)
}

// Bound the influence of the 93 ms analysis window on consonants and releases.
// Measure the shorter energy window at the edges of each decoded run.
fn trim_edges(frames: &mut [PitchFrame]) {
    let mut i = 0;
    while i < frames.len() {
        let start = i;
        let Some(pitch) = frames[i].midi else {
            i += 1;
            continue;
        };
        let mut peak = 0f64;
        while i < frames.len() && frames[i].midi == Some(pitch) {
            peak = peak.max(frames[i].rms);
            i += 1;
        }
        let run = &mut frames[start..i];
        for f in run.iter_mut().rev().take(10) {
            if f.local_rms.unwrap_or_default() >= 0.70 * peak {
                break;
            }
            f.midi = None;
        }
        for f in run.iter_mut().take(5) {
            if f.local_rms.unwrap_or_default() >= 0.455 * peak {
                break;
            }
            f.midi = None;
        }
    }
}

pub(super) fn split_repeats(
    frames: &[PitchFrame],
    spans: Vec<PitchedSpan>,
    minimum: f64,
) -> Vec<PitchedSpan> {
    let power = |f: &PitchFrame| f.local_rms.unwrap_or_default().powi(2);
    let mean = |s: &[PitchFrame]| s.iter().map(power).sum::<f64>() / s.len() as f64;
    let mut out = Vec::with_capacity(spans.len());
    for mut span in spans {
        let start = frames.partition_point(|f| f.time_seconds < span.start_seconds + minimum);
        for i in start.max(8)..frames.len().saturating_sub(8) {
            let t = frames[i].time_seconds;
            if t + minimum >= span.end_seconds {
                break;
            }
            if t - span.start_seconds < minimum {
                continue;
            }
            let valley = mean(&frames[i - 2..i]);
            let before = mean(&frames[i - 8..i - 3]);
            let after = mean(&frames[i + 1..i + 7]);
            if valley < before.min(after) * 0.49
                && power(&frames[i]) > valley * 1.8
                && power(&frames[i]) > after * 0.22
            {
                out.push(PitchedSpan {
                    end_seconds: t,
                    ..span.clone()
                });
                span.start_seconds = t;
            }
        }
        out.push(span);
    }
    out
}
