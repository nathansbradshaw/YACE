//! Turn a slow, ringing chord into one playable strum. Keep the model's
//! individual pitch candidates intact for transcription review.
use crate::{
    mapping::{PitchCandidateEvidence, PitchCandidateSource, PitchNote},
    review,
};

/// Use the same 22.05 kHz spectra as the transient detector. A transient
/// during a long decay can be tiny relative to the sound already present.
pub(super) fn attacks(audio: &[f32], picks: &mut Vec<f64>) -> Vec<review::Attack> {
    // Six 220-sample hops span about 60 ms. Compare both magnitude and
    // energy so a narrow overtone or broadband hiss alone isn't a pick.
    let mut history = [[0f32; 256]; 6];
    let mut renewed = Vec::new();
    let peaks = review::attacks_with_spectra(audio, |bins| {
        let previous = &mut history[renewed.len() % 6];
        let (mut rise, mut total, mut power_rise, mut power) = (0., 0., 0., 0.);
        for bin in 3..256 {
            let amplitude = bins[bin].norm();
            let delta = (amplitude - previous[bin]).max(0.);
            previous[bin] = amplitude;
            rise += delta;
            total += amplitude;
            power_rise += delta * delta;
            power += amplitude * amplitude;
        }
        renewed.push(rise >= 0.40 * total.max(0.01) && power_rise >= 0.23 * power.max(0.0001));
    });
    for peak in &peaks {
        let frame = (peak.time * 22050. / 220.).round() as usize;
        // Keep the first transient of a rolled pick. This debounce only
        // proposes chord regions. It never rate-limits ordinary playing.
        if renewed[frame..(frame + 7).min(renewed.len())].contains(&true)
            && picks.last().is_none_or(|last| peak.time - last > 0.140)
        {
            picks.push(peak.time);
        }
    }
    peaks
}

pub(super) fn arrange(
    notes: &[PitchCandidateEvidence],
    picks: &[f64],
    duration: f64,
) -> Vec<PitchNote> {
    let mut out = Vec::with_capacity(notes.len());
    let mut cursor = 0;
    for (index, &pick) in picks.iter().enumerate() {
        let end = picks
            .get(index + 1)
            .copied()
            .unwrap_or(duration)
            .min(pick + 3.);
        if end - pick < 0.90 {
            continue;
        }
        // Reserve the next attack's early detections for its own strum.
        let first = notes
            .partition_point(|e| e.candidate.start < pick - 0.055)
            .max(cursor);
        let limit = notes.partition_point(|e| e.candidate.start < end - 0.055);
        if first >= limit {
            continue;
        }
        let group = &notes[first..limit];
        let initial = group.partition_point(|e| e.candidate.start <= pick + 0.165);
        let mut chord: Vec<_> = group[..initial]
            .iter()
            .filter(|e| e.candidate.pitch >= 40)
            .collect();
        let Some(first_tone) = chord.first() else {
            continue;
        };
        let start = first_tone.candidate.start;
        if !chord.iter().any(|e| e.candidate.end >= pick + 0.45)
            || !chord
                .iter()
                .any(|e| e.source == PitchCandidateSource::NetworkOnset)
        {
            continue;
        }
        // Two distinct confident starts suggest separate plucks or an arpeggio.
        let mut strong = chord.iter().filter(|e| e.onset_score >= 0.85);
        if let Some(a) = strong.next()
            && strong.any(|b| b.candidate.start - a.candidate.start > 0.055)
        {
            continue;
        }
        chord.sort_by_key(|e| e.candidate.pitch);
        chord.dedup_by_key(|e| e.candidate.pitch);
        if chord.len() < 2 {
            continue;
        }

        let mut through = group[..initial]
            .iter()
            .map(|e| e.candidate.end)
            .fold(0f64, f64::max);
        let mut consumed = initial;
        for e in &group[initial..] {
            let p = &e.candidate;
            // Stop at rests and independently supported later notes.
            if p.start > through + 0.025
                || (e.onset_score >= 0.8
                    && (p.confidence >= 0.60
                        || !chord.iter().any(|tone| tone.candidate.pitch == p.pitch)))
            {
                break;
            }
            through = through.max(p.end);
            consumed += 1;
        }
        out.extend(notes[cursor..first].iter().map(|e| e.candidate.clone()));
        for tone in chord {
            let mut note = tone.candidate.clone();
            note.start = start;
            // Join evidence for the same ringing string only across contiguous
            // cells. Never stretch a note to the next strum by default.
            for e in &group[..consumed] {
                if e.candidate.pitch == note.pitch && e.candidate.start <= note.end + 0.025 {
                    note.end = note.end.max(e.candidate.end);
                }
            }
            out.push(note);
        }
        cursor = first + consumed;
    }
    out.extend(notes[cursor..].iter().map(|e| e.candidate.clone()));
    out
}

/// Very short strums can also arrive as several overlapping string starts.
/// Bound the group to the first string, never to the previous string, so
/// a run of fast picks cannot chain together into one long chord.
pub(super) fn group_strings(
    notes: &mut [PitchNote],
    picks: &[f64],
    candidates: &[PitchCandidateEvidence],
    peaks: &[review::Attack],
) {
    for (index, &pick) in picks.iter().enumerate() {
        let first = notes.partition_point(|n| n.start < pick - 0.055);
        let Some(initial) = notes.get(first) else {
            continue;
        };
        let anchor = initial.start;
        if anchor > pick + 0.090 || initial.pitch < 40 {
            continue;
        }
        let end = picks
            .get(index + 1)
            .map_or(anchor + 0.18, |next| (next - 0.055).min(anchor + 0.18));
        let mut count = 0;
        for note in &notes[first..] {
            if note.start >= end {
                break;
            }
            let delay = note.start - anchor;
            let group = &notes[first..first + count];
            if delay > 0.025 {
                let k = candidates.partition_point(|e| e.candidate.start < note.start);
                // Preserve newly picked notes. Only a weak late string without
                // its own transient can join an already established chord.
                let strength = candidates[k..]
                    .iter()
                    .take_while(|e| e.candidate.start == note.start)
                    .find(|e| e.candidate.pitch == note.pitch)
                    .map_or(1., |e| e.onset_score);
                let near = review::nearest(note.start, peaks)
                    .is_some_and(|p| (p.time - note.start).abs() < 0.035);
                if delay > 0.075 && (strength >= 0.60 || count < 2 || near) {
                    break;
                }
                if delay > 0.055 && strength >= 0.75 {
                    break;
                }
                if group.iter().any(|p| {
                    p.pitch == note.pitch && (strength >= 0.60 || p.end + 0.025 < note.start)
                }) {
                    break;
                }
                if !group.iter().any(|p| p.end >= note.start + 0.025) {
                    break;
                }
            }
            count += 1;
        }
        if count >= 2
            && notes[first..first + count]
                .iter()
                .any(|n| n.pitch >= 40 && n.start > anchor + 0.025)
        {
            let group = &mut notes[first..first + count];
            // Stay within the measured spread of the strings.
            let time = pick.clamp(anchor, group[count - 1].start.min(anchor + 0.05));
            if group.iter().all(|p| p.end > time) {
                for n in group {
                    n.start = time;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn group_strings_on_one_attack_without_eating_a_new_pick() {
        let raw = vec![
            tone(0.19, 0.5, 52, 0.83),
            tone(0.24, 0.5, 56, 0.65),
            tone(0.30, 0.5, 59, 0.42),
            tone(0.35, 0.6, 64, 0.50),
            tone(0.53, 0.8, 52, 0.9),
            tone(0.59, 0.8, 52, 0.87),
        ];
        let mut notes: Vec<_> = raw.iter().map(|e| e.candidate.clone()).collect();
        let peaks = [0.2, 0.35, 0.53, 0.59].map(|time| review::Attack { time, strength: 1. });
        group_strings(&mut notes, &[0.2, 0.53], &raw, &peaks);
        let times: Vec<_> = notes.iter().map(|n| n.start).collect();
        assert_eq!(times, [0.2, 0.2, 0.2, 0.35, 0.53, 0.59]);
        assert_eq!(raw[2].candidate.start, 0.30);
    }
    fn tone(start: f64, end: f64, pitch: u8, onset_score: f32) -> PitchCandidateEvidence {
        PitchCandidateEvidence {
            candidate: PitchNote {
                start,
                end,
                pitch,
                confidence: 0.75,
            },
            source: if onset_score >= 0.5 {
                PitchCandidateSource::NetworkOnset
            } else {
                PitchCandidateSource::FrameRecovery
            },
            onset_score,
            inferred_onset_score: onset_score,
        }
    }

    #[test]
    fn late_partials_and_split_cells_make_one_chord_until_the_next_pick() {
        let raw = vec![
            tone(0.19, 0.7, 52, 0.8),
            tone(0.26, 1.4, 59, 0.7),
            tone(0.62, 0.9, 64, 0.25),
            tone(0.7, 1.3, 52, 0.55),
            tone(1.19, 1.4, 59, 0.45),
            tone(1.61, 1.8, 52, 0.9),
        ];
        let result = arrange(&raw, &[0.2, 1.6], 2.);
        assert_eq!(
            result
                .iter()
                .map(|p| (p.start, p.end, p.pitch))
                .collect::<Vec<_>>(),
            [(0.19, 1.3, 52), (0.19, 1.4, 59), (1.61, 1.8, 52)]
        );
        assert_eq!(raw[1].candidate.start, 0.26);
        assert_eq!(arrange(&raw, &[], 2.).len(), raw.len());
    }

    #[test]
    fn preserve_picking_arpeggios_and_reentry_after_a_rest() {
        let mut raw = vec![
            tone(0.19, 0.9, 52, 0.95),
            tone(0.28, 0.8, 57, 0.94),
            tone(0.5, 0.81, 64, 0.45),
        ];
        assert_eq!(arrange(&raw, &[0.2], 2.).len(), 3);
        raw[1].onset_score = 0.75;
        assert_eq!(arrange(&raw, &[0.2, 0.51, 0.75], 2.).len(), 3);
        raw.push(tone(0.76, 0.9, 52, 0.91));
        raw.push(tone(1.25, 1.42, 62, 0.52));
        let starts = |raw: &[_]| {
            arrange(raw, &[0.2], 2.)
                .iter()
                .map(|n| n.start)
                .collect::<Vec<_>>()
        };
        assert_eq!(starts(&raw), [0.19, 0.19, 0.76, 1.25]);
        raw.remove(3);
        assert_eq!(starts(&raw), [0.19, 0.19, 1.25]);
    }

    #[test]
    fn two_picked_chords_with_ringing_and_gain_changes() {
        for gain in [0.05, 0.5] {
            let pcm: Vec<f32> = (0..66150)
                .map(|i| {
                    let t = i as f64 / 22050.;
                    if t < 0.2 {
                        return 0.;
                    }
                    let age = if t < 1.6 { t - 0.2 } else { t - 1.6 };
                    let phase = std::f64::consts::TAU * age;
                    (gain * (-1.5 * age).exp() * ((165. * phase).sin() + (247. * phase).sin()))
                        as f32
                })
                .collect();
            let mut picks = Vec::new();
            attacks(&pcm, &mut picks);
            assert_eq!(picks.len(), 2);
            for (p, t) in picks.iter().zip([0.2, 1.6]) {
                assert!((p - t).abs() < 0.025);
            }
        }
    }
}
