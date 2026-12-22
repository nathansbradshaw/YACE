//! Offline A/B test for a strong second harmonic in a solo vocal stem.
//! The Standard draft stays intact. No chart, project or model is written.
use anyhow::{Result, ensure};
use chart_engine::{
    models,
    timing::TempoMap,
    vocal_generation::{PitchFrame, PitchSupport, PitchedSpan, Policy, generate_pcm},
};
use clap::Parser;
use serde_json::json;
use std::path::PathBuf;

const RATE: usize = 22_050;
const WINDOW: usize = 2048;

#[derive(Parser)]
struct Args {
    /// Isolated vocal recording. Analysis uses the original audio clock.
    stem: PathBuf,
}

// Compare identical source samples for both lags. Fractional delay matters:
// rounding the shorter lag can make even a clean high tone look octave-wrong.
fn supports_lower(samples: &[f32], midi: f64) -> bool {
    let period = RATE as f64 / (440. * 2f64.powf((midi - 69.) / 12.));
    let count = samples.len() - (2. * period).floor() as usize - 1;
    let mean = samples.iter().map(|&x| x as f64).sum::<f64>() / samples.len() as f64;
    let correlation = |lag: f64| {
        let offset = lag.floor() as usize;
        let fraction = lag.fract();
        let (mut xy, mut xx, mut yy) = (0., 0., 0.);
        for i in 0..count {
            let x = samples[i] as f64 - mean;
            let a = samples[i + offset] as f64;
            let b = samples[i + offset + 1] as f64;
            let y = a + fraction * (b - a) - mean;
            xy += x * y;
            xx += x * x;
            yy += y * y;
        }
        xy / (xx * yy).sqrt().max(f64::EPSILON)
    };
    let full = correlation(2. * period);
    full >= 0.92 && full - correlation(period) >= 0.04
}

fn vote(signal: &[f32], frame: &PitchFrame, note: u8) -> bool {
    let Some(pitch) = frame.midi else {
        return false;
    };
    if frame.support != PitchSupport::Consensus || pitch.round() != f64::from(note) {
        return false;
    }
    let center = (frame.time_seconds * RATE as f64).round() as usize;
    center
        .checked_sub(WINDOW / 2)
        .and_then(|start| signal.get(start..start + WINDOW))
        .is_some_and(|samples| supports_lower(samples, pitch))
}

fn propose(signal: &[f32], frames: &[PitchFrame], note: &PitchedSpan) -> Option<usize> {
    if note.midi < 48 || frames.len() < 8 {
        return None;
    }
    let votes = frames.iter().filter(|f| vote(signal, f, note.midi)).count();
    // Abstentions count against the change. Never fill gaps or move boundaries.
    (votes * 3 >= frames.len() * 2).then_some(votes)
}

fn main() -> Result<()> {
    let args = Args::parse();
    let hash = models::hash_file(&args.stem)?;
    let signal = models::decode(&args.stem, RATE as u32, 1)?;
    ensure!(
        models::hash_file(&args.stem)? == hash,
        "Stem changed during decode"
    );
    let draft = generate_pcm(
        &signal,
        &hash,
        &hash,
        signal.len() as f64 / RATE as f64,
        &TempoMap::constant(120.)?,
        None,
        None,
        &Policy::default(),
    )?;
    let mut trial = draft.pitch_candidates.clone();
    let mut changes = Vec::new();
    for note in &mut trial {
        let start = draft
            .pitch_frames
            .partition_point(|f| f.time_seconds < note.start_seconds);
        let end = draft
            .pitch_frames
            .partition_point(|f| f.time_seconds < note.end_seconds);
        if let Some(votes) = propose(&signal, &draft.pitch_frames[start..end], note) {
            changes.push(json!({"start": note.start_seconds, "end": note.end_seconds,
                "from": note.midi, "to": note.midi - 12, "votes": votes, "frames": end-start}));
            note.midi -= 12;
        }
    }
    serde_json::to_writer(
        std::io::stdout().lock(),
        &json!({
            "experiment": "double-period-v1", "status": "listening_review_only",
            "stem_sha256": hash, "baseline_algorithm": draft.algorithm,
            "baseline": draft.pitch_candidates, "trial": trial, "changes": changes
        }),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn gain_and_detector_jitter_do_not_demote_a_genuine_upper_register() {
        for gain in [1., 0.01] {
            for (odd, expected) in [(0., false), (0.22, true)] {
                let samples: Vec<_> = tone(odd).into_iter().map(|x| x * gain).collect();
                for pitch in [77.9, 78., 78.1] {
                    assert_eq!(supports_lower(&samples[..WINDOW], pitch), expected);
                }
            }
        }
    }

    use super::*;

    fn tone(odd: f64) -> Vec<f32> {
        (0..RATE / 2)
            .map(|i| {
                let phase = std::f64::consts::TAU * 370. * i as f64 / RATE as f64;
                (0.4 * ((2. * phase).sin() + odd * (3. * phase).sin()) + 0.02) as f32
            })
            .collect()
    }

    #[test]
    fn weak_odd_harmonic_distinguishes_missing_fundamental_from_real_high_note() {
        assert!(supports_lower(&tone(0.22)[..WINDOW], 78.));
        assert!(!supports_lower(&tone(0.)[..WINDOW], 78.));
        assert!(!supports_lower(&[0.; WINDOW], 78.));
    }

    #[test]
    fn isolated_evidence_and_unsupported_gaps_cannot_force_a_change() {
        let samples = tone(0.22);
        let mut frames: Vec<_> = (10..22)
            .map(|i| PitchFrame {
                time_seconds: i as f64 / 100.,
                midi: Some(78.),
                yin_midi: Some(78.),
                mcleod_midi: Some(78.),
                clarity: 0.95,
                rms: 0.28,
                local_rms: Some(0.28),
                local_energy_active: Some(true),
                support: PitchSupport::Consensus,
            })
            .collect();
        let note = PitchedSpan {
            start_seconds: 0.1,
            end_seconds: 0.22,
            midi: 78,
            clarity: 0.95,
        };
        assert_eq!(propose(&samples, &frames, &note), Some(12));
        assert_eq!(propose(&samples, &frames[..3], &note), None);
        assert_eq!(propose(&tone(0.), &frames, &note), None);
        for frame in &mut frames[..5] {
            frame.midi = None;
        }
        assert_eq!(propose(&samples, &frames, &note), None);
    }
}
