//! Turn a slow, ringing chord into one playable strum. Keep the model's
//! individual pitch candidates intact for transcription review.
use crate::{
    mapping::{GUITAR_CHORD_WINDOW, PitchCandidateEvidence, PitchCandidateSource, PitchNote},
    review,
};

const PICK_DEBOUNCE: f64 = 0.140;

/// Use the same 22.05 kHz spectra as the transient detector. A transient
/// during a long decay can be tiny relative to the sound already present.
pub(super) fn attacks(audio: &[f32], picks: &mut Vec<f64>) -> (Vec<review::Attack>, Vec<bool>) {
    // Six 220-sample hops span about 60 ms. Compare both magnitude and
    // energy so a narrow overtone or broadband hiss alone isn't a pick.
    let mut history = [[0f32; 256]; 6];
    let mut renewed = Vec::new();
    let mut bands = [[0f32; 8]; 6];
    let mut frames = Vec::new();
    let peaks = review::attacks_with_spectra(audio, |bins| {
        // Eight expanding bands from about 65 Hz to 5.5 kHz.
        bands.rotate_left(1);
        for (k, range) in [3, 7, 12, 20, 32, 53, 95, 165, 256].windows(2).enumerate() {
            bands[5][k] = bins[range[0]..range[1]].iter().map(|z| z.norm_sqr()).sum();
        }
        let i = frames.len();
        if i >= 6 {
            frames[i - 1] = fresh_attack(&bands);
        }
        frames.push(true);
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
            && picks
                .last()
                .is_none_or(|last| peak.time - last > PICK_DEBOUNCE)
        {
            picks.push(peak.time);
        }
    }
    (peaks, frames)
}

// Compare two 20 ms windows 40 ms apart. A new pick may show up as
// overall power, a broad rise, or a quieter burst in the upper strings.
fn fresh_attack(history: &[[f32; 8]; 6]) -> bool {
    let (mut prior, mut total, mut rising, mut bright) = (0., 0., 0, 0);
    for (k, &first) in history[0].iter().enumerate() {
        let a = first + history[1][k];
        let b = history[4][k] + history[5][k];
        prior += a;
        total += b;
        rising += usize::from(b > 1.5 * a);
        bright += usize::from(k >= 4 && b > 1.8 * a);
    }
    (total - prior) > 0.35 * total.max(1e-10) || rising >= 3 || bright >= 2
}

fn has_attack(frames: &[bool], time: f64) -> bool {
    let center = (time * 22050. / 220.).round() as usize;
    // Leave attacks at the recording edges alone.
    center < 5 || center + 4 > frames.len() || frames[center - 5..center + 4].contains(&true)
}

fn transient_strength(peaks: &[review::Attack], time: f64) -> f32 {
    let first = peaks.partition_point(|p| p.time < time - 0.045);
    peaks[first..]
        .iter()
        .take_while(|p| p.time <= time + 0.045)
        .map(|p| p.strength)
        .fold(0f32, f32::max)
}

// A soft first strum can lead into two louder ones. Only protect a
// regular run of consecutive transients, within about one and a half
// 10 ms analysis hops of equal spacing.
fn starts_regular_run(peaks: &[review::Attack], time: f64) -> bool {
    let i = peaks.partition_point(|p| p.time < time - 0.025);
    let Some([first, second, third, ..]) = peaks.get(i..) else {
        return false;
    };
    let gap = second.time - first.time;
    first.time <= time + 0.025
        && (0.1..0.65).contains(&gap)
        && (third.time - second.time - gap).abs() < 0.015
}

// Only question isolated, weak onsets over two still-sounding strings.
// Keep raw model evidence intact for transcription review.
pub(super) fn resolve_overlaps(
    notes: &[PitchCandidateEvidence],
    picks: &[f64],
    peaks: &[review::Attack],
    frames: &[bool],
) -> Vec<PitchCandidateEvidence> {
    let mut anchor = None::<f64>;
    let mut out = Vec::<PitchCandidateEvidence>::with_capacity(notes.len());
    let mut last = [None::<usize>; 256];
    let mut remaining = notes;
    while let Some(e) = remaining.first() {
        let n = &e.candidate;
        let t = n.start;
        let (group, next) =
            remaining.split_at(remaining.partition_point(|x| x.candidate.start <= t + 0.025));
        remaining = next;
        let pick = picks.partition_point(|&p| p <= t - 0.055);
        if group.len() == 1
            && n.pitch >= 40
            && e.source != PitchCandidateSource::FrameRecovery
            && e.onset_score < 0.60
            && n.confidence < 0.55
            && next.first().is_none_or(|x| x.candidate.start > t + 0.055)
            && picks.get(pick).is_none_or(|&p| p >= t + 0.055)
            && !has_attack(frames, t)
            && !starts_regular_run(peaks, t)
            && anchor.is_some_and(|s| {
                t - s > PICK_DEBOUNCE
                    && transient_strength(peaks, t) < 0.30 * transient_strength(peaks, s)
            })
            && last
                .iter()
                .flatten()
                .filter(|&&k| {
                    let prev = &out[k].candidate;
                    prev.pitch >= 40 && prev.start <= t - 0.075 && prev.end >= t - 0.015
                })
                .take(2)
                .count()
                == 2
        {
            if let Some(k) = last[n.pitch as usize]
                && out[k].candidate.end + 0.025 >= t
            {
                let prev = &mut out[k].candidate;
                // A quiet middle pick in a run on one string can be
                // much weaker than the chord that started the run.
                let repeated = next
                    .iter()
                    .take_while(|x| x.candidate.start <= t + 0.65)
                    .find(|x| x.candidate.pitch == n.pitch)
                    .is_some_and(|x| ((x.candidate.start - t) - (t - prev.start)).abs() < 0.065);
                if !repeated {
                    prev.end = prev.end.max(n.end);
                    continue;
                }
            } else {
                continue;
            }
        }
        if group.iter().any(|x| x.candidate.pitch >= 40) && anchor.is_none_or(|s| t - s > 0.060) {
            anchor = Some(t);
        }
        for x in group {
            last[x.candidate.pitch as usize] = Some(out.len());
            out.push(x.clone());
        }
    }
    out
}

// Pitch analysis uses 11.025 kHz mono audio on both clients.
fn energy(samples: &[f32]) -> f32 {
    samples.iter().map(|v| v * v).sum()
}

/// An uninterrupted decay can produce new model onsets at window boundaries,
/// even several seconds after the last real strum. Compare 200 ms windows
/// against that strum and against the immediate lead-in. A rise of 3 dB
/// protects a soft re-entry unless the signal is down by more than 50 dB.
fn fading(audio: &[f32], start: f64, time: f64) -> bool {
    let power = |at: f64| {
        let first = (at * 11025.).round() as usize;
        audio.get(first..first + 2205).map(energy)
    };
    let (Some(anchor), Some(prior), Some(now)) =
        (power(start), power(time - 0.28), power(time - 0.08))
    else {
        return false;
    };
    now < anchor * 0.00001 || (now < anchor * 0.20 && now < prior * 2.)
}

/// Muting the strings can trigger several apparent notes as power falls.
/// Require a drop of at least 6 dB across the proposed attack that persists
/// in the following 50 ms. Missing samples never count as a drop.
fn releasing(audio: &[f32], time: f64) -> bool {
    const BLOCK: usize = 551;
    let at = (time * 11025.).round() as usize;
    let Some(window) = at
        .checked_sub(2 * BLOCK)
        .and_then(|start| audio.get(start..at + 2 * BLOCK))
    else {
        return false;
    };
    let before = energy(&window[..BLOCK]);
    let lead = energy(&window[BLOCK..2 * BLOCK]);
    let attack = energy(&window[2 * BLOCK..3 * BLOCK]);
    let after = energy(&window[3 * BLOCK..]);
    attack < before * 0.25 && after < before * 0.25 && attack < lead * 0.6
}

/// A weak cluster can mark the end of a chord instead of a new pick.
/// Require two distinct pitches in the preceding stroke. A single fresh
/// string, including a quiet attack on the expected beat, protects the group.
fn muted_chord(
    audio: &[f32],
    prior: &[PitchCandidateEvidence],
    incoming: &[PitchCandidateEvidence],
    previous: Option<f64>,
    start: f64,
    strength: impl Fn(f64) -> f32,
) -> bool {
    let t = incoming[0].candidate.start;
    if !(PICK_DEBOUNCE..0.8).contains(&(t - start)) || !releasing(audio, t) {
        return false;
    }
    // The model can place a quiet chord change slightly behind the beat.
    if let Some(prev) = previous {
        let beat = start + (start - prev);
        if (t - beat).abs() <= 0.075 && strength(beat) > 0. {
            return false;
        }
    }
    let mut pitches = prior
        .iter()
        .rev()
        .take_while(|e| e.candidate.start >= start)
        .map(|e| e.candidate.pitch)
        .filter(|&p| p >= 40);
    let Some(first) = pitches.next() else {
        return false;
    };
    // An octave alone may be a harmonic of a solo note.
    if !pitches.any(|pitch| pitch % 12 != first % 12) {
        return false;
    }
    incoming
        .iter()
        .take_while(|other| other.candidate.start - t <= GUITAR_CHORD_WINDOW)
        .all(|other| {
            let p = &other.candidate;
            other.onset_score < 0.60
                && (other.source != PitchCandidateSource::NetworkOnset || p.confidence < 0.50)
                && (strength(p.start) == 0. || super::already_ringing(audio, p))
        })
}

/// Suppress spurious model starts during fades and chord releases. Only
/// extend a string when there is contiguous evidence for its pitch.
pub(super) fn join_chord_tails(
    candidates: &[PitchCandidateEvidence],
    picks: &[f64],
    peaks: &[review::Attack],
    audio: &[f32],
) -> Vec<PitchCandidateEvidence> {
    let mut kept: Vec<PitchCandidateEvidence> = Vec::with_capacity(candidates.len());
    let mut last = [None::<usize>; 256];
    let strength = |time| transient_strength(peaks, time);
    // A quiet beat can be part of the same regular strumming pattern.
    // Track distinct starts, ignoring the spread of a rolled chord.
    let mut previous = None::<f64>;
    let mut latest = None::<f64>;
    for (index, e) in candidates.iter().enumerate() {
        let n = &e.candidate;
        let t = n.start;
        let pitch = n.pitch as usize;
        if n.pitch >= 40
            && e.onset_score < 0.75
            && let Some(s) = latest
            && t - s >= 1.
            && review::nearest(t, peaks).is_none_or(|p| (p.time - t).abs() > 0.10)
            && fading(audio, s, t)
        {
            if let Some(k) = last[pitch] {
                let held = &mut kept[k].candidate;
                if held.end + 0.025 >= t {
                    held.end = held.end.max(n.end);
                }
            }
            continue;
        }
        let recovered = e.source == PitchCandidateSource::FrameRecovery;
        let chord_age = if recovered { 0.060 } else { 0.080 };
        let i = picks.partition_point(|&p| p < t - 0.055);
        let no_pick = picks.get(i).is_none_or(|&p| p > t + 0.055);
        if n.pitch >= 40
            && e.onset_score < 0.60
            && no_pick
            && let Some(start) = latest
            && muted_chord(
                audio,
                &kept,
                &candidates[index..],
                previous,
                start,
                strength,
            )
        {
            continue;
        }
        let regular = previous
            .zip(latest)
            .is_some_and(|(a, b)| ((t - b) - (b - a)).abs() <= 0.040);
        if n.pitch >= 40
            && e.onset_score < 0.70
            && no_pick
            && last
                .iter()
                .flatten()
                .filter(|&&k| {
                    let x = &kept[k].candidate;
                    x.pitch >= 40 && x.start <= t - chord_age && x.end >= t
                })
                .take(2)
                .count()
                == 2
        {
            let current = strength(t);
            if !regular && let Some(k) = last[pitch] {
                let prev = &mut kept[k].candidate;
                // A later pick can leave the old pitch ringing underneath
                // it. Returning to that pitch is a new event, as in a trill.
                if latest.is_some_and(|start| prev.start >= start)
                    && prev.end == t
                    // The pick detector ignores nearby attacks. Its silence
                    // inside that interval cannot rule out a rapid repeat.
                    && t - prev.start > PICK_DEBOUNCE
                    && current < 0.5 * strength(prev.start)
                    && super::already_ringing(audio, n)
                {
                    prev.end = n.end;
                    continue;
                }
            }
            // Only consider weak, isolated starts. Preserve simultaneous
            // strings and returns to a previously sounding pitch.
            // A regular gap alone is not evidence of a pick. For a small
            // transient, check the actual partial against the audio as well.
            let weak = (recovered && e.onset_score < 0.40)
                || (e.source == PitchCandidateSource::NetworkOnset
                    && e.onset_score < 0.60
                    && n.confidence < 0.50);
            if weak
                && last[pitch].is_none_or(|k| kept[k].candidate.end < t)
                && (current == 0.
                    || latest
                        .and_then(|s| {
                            review::nearest(s, peaks).filter(|p| (p.time - s).abs() <= 0.045)
                        })
                        .is_some_and(|p| current < 0.25 * p.strength))
                && (index == 0 || t - candidates[index - 1].candidate.start > 0.025)
                && candidates
                    .get(index + 1)
                    .is_none_or(|next| next.candidate.start - t > 0.025)
                && ((current == 0. && recovered && e.inferred_onset_score < 0.40)
                    || super::already_ringing(audio, n))
            {
                continue;
            }
        }
        if n.pitch >= 40 && latest.is_none_or(|b| t - b > 0.060) {
            previous = latest;
            latest = Some(t);
        }
        last[pitch] = Some(kept.len());
        kept.push(e.clone());
    }
    kept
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
            if delay > GUITAR_CHORD_WINDOW {
                let strength = onset_score(note, candidates);
                let near = review::nearest(note.start, peaks)
                    .is_some_and(|p| (p.time - note.start).abs() < 0.035);
                if delay > 0.075 && (strength >= 0.60 || count < 2 || near) {
                    break;
                }
                // A low string can precede the measured pick by several frames.
                // Keep a strong high string with it only if they share that pick.
                if delay > 0.055
                    && strength >= 0.75
                    && !review::nearest(note.start, peaks)
                        .is_some_and(|peak| peak.time == pick && (note.start - pick).abs() <= 0.045)
                {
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
                .any(|n| n.pitch >= 40 && n.start > anchor + GUITAR_CHORD_WINDOW)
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
    align_late_strings(notes, peaks, candidates);
}

fn onset_score(note: &PitchNote, candidates: &[PitchCandidateEvidence]) -> f32 {
    let k = candidates.partition_point(|e| e.candidate.start < note.start);
    candidates[k..]
        .iter()
        .take_while(|e| e.candidate.start == note.start)
        .find(|e| e.candidate.pitch == note.pitch)
        .map_or(1., |e| e.onset_score)
}

/// A rolled chord can straddle the mapper's 25 ms boundary. A pair of
/// overlapping strings can share a stroke even in distorted audio where
/// neither triggered the broadband detector. Longer rolls need a transient.
fn align_late_strings(
    notes: &mut [PitchNote],
    peaks: &[review::Attack],
    candidates: &[PitchCandidateEvidence],
) {
    let mut first = 0;
    while first < notes.len() {
        let anchor = notes[first].start;
        // Use the mapper's 25 ms chord width. Never grow the anchor chord
        // as we absorb late strings, or adjacent strums could chain together.
        let chord_end =
            first + notes[first..].partition_point(|n| n.start <= anchor + GUITAR_CHORD_WINDOW);
        let mut next = chord_end;
        let peak = review::nearest(anchor, peaks).filter(|p| (p.time - anchor).abs() <= 0.045);
        while next < notes.len() && notes[next].start - anchor <= 0.100 {
            let t = notes[next].start;
            let end = next + notes[next..].partition_point(|n| n.start <= t + GUITAR_CHORD_WINDOW);
            // Two overlapping notes within 50 ms can be one rolled dyad.
            // For a longer roll require two ringing strings and a transient.
            let short = notes[end - 1].start - anchor <= 0.050;
            let sounding = notes[first..chord_end]
                .iter()
                .filter(|p| p.pitch >= 40 && p.end >= t + 0.025)
                .take(2)
                .count();
            if sounding == 0 || (!short && (sounding < 2 || peak.is_none())) {
                break;
            }
            // Keep the whole group if any string is independently picked.
            if notes[next..end].iter().any(|n| {
                n.start - anchor > 0.100
                    || review::nearest(n.start, peaks).is_some_and(|p| {
                        peak.is_none_or(|a| a.time != p.time) && (n.start - p.time).abs() <= 0.055
                    })
                    || onset_score(n, candidates) >= 0.75
                    || notes[first..next].iter().any(|x| x.pitch == n.pitch)
            }) {
                break;
            }
            next = end;
        }
        if next > chord_end {
            // Move the whole group together to keep starts sorted.
            for note in &mut notes[first..next] {
                note.start = anchor;
            }
        }
        first = next;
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
    #[test]
    fn quiet_split_extends_a_chord_but_a_new_pick_or_regular_beat_survives() {
        let mut raw = vec![
            tone(0.3, 0.5, 69, 0.9),
            tone(0.3, 0.7, 62, 0.8),
            tone(0.5, 0.7, 69, 0.58),
        ];
        let audio: Vec<_> = (0..11025)
            .map(|i| (std::f32::consts::TAU * 440. * i as f32 / 11025.).sin() * 0.2)
            .collect();
        let peaks = [
            review::Attack {
                time: 0.3,
                strength: 100.,
            },
            review::Attack {
                time: 0.5,
                strength: 30.,
            },
        ];
        let joined = join_chord_tails(&raw, &[0.3], &peaks, &audio);
        assert_eq!(joined.len(), 2);
        assert_eq!(joined[0].candidate.end, 0.7);
        assert_eq!(raw[0].candidate.end, 0.5);
        assert_eq!(join_chord_tails(&raw, &[0.3, 0.5], &peaks, &audio).len(), 3);
        let mut picked = audio.clone();
        for x in &mut picked[5513..] {
            *x *= 3.;
        }
        assert_eq!(join_chord_tails(&raw, &[0.3], &peaks, &picked).len(), 3);
        let mut fast = raw.clone();
        fast[0].candidate.end = 0.42;
        fast[2].candidate.start = 0.42;
        assert_eq!(join_chord_tails(&fast, &[0.3], &peaks, &audio).len(), 3);

        let mut alternating = raw.clone();
        alternating.insert(2, tone(0.42, 0.62, 71, 0.95));
        assert_eq!(
            join_chord_tails(&alternating, &[0.3, 0.42], &peaks, &audio).len(),
            4
        );
        raw.insert(0, tone(0.1, 0.25, 62, 0.8));
        assert_eq!(join_chord_tails(&raw, &[0.1, 0.3], &peaks, &audio).len(), 4);
    }

    #[test]
    fn weak_frame_needs_a_sounding_chord_and_no_local_attack_to_be_ignored() {
        let raw = vec![
            tone(0.2, 0.7, 50, 0.9),
            tone(0.21, 0.7, 57, 0.8),
            tone(0.4, 0.65, 69, 0.21),
        ];
        let peaks = [review::Attack {
            time: 0.4,
            strength: 1.,
        }];
        assert_eq!(join_chord_tails(&raw, &[], &[], &[]).len(), 2);
        assert_eq!(join_chord_tails(&raw[1..], &[], &[], &[]).len(), 2);
        assert_eq!(join_chord_tails(&raw, &[], &peaks, &[]).len(), 3);
    }

    #[test]
    fn a_weak_frame_on_the_beat_still_needs_pick_evidence() {
        let mut raw = vec![
            tone(0.1, 0.25, 57, 0.9),
            tone(0.3, 0.7, 57, 0.8),
            tone(0.31, 0.7, 62, 0.85),
            tone(0.5, 0.6, 69, 0.2),
        ];
        assert_eq!(join_chord_tails(&raw, &[], &[], &[]).len(), 3);
        raw.push(tone(0.51, 0.8, 65, 0.85));
        assert_eq!(join_chord_tails(&raw, &[], &[], &[]).len(), 5);
    }

    #[test]
    fn a_soft_pick_can_renew_a_ringing_partial() {
        let raw = [
            tone(0.2, 0.8, 57, 0.85),
            tone(0.21, 0.75, 62, 0.82),
            tone(0.5, 0.7, 69, 0.25),
        ];
        let mut peaks = [
            review::Attack {
                time: 0.2,
                strength: 100.,
            },
            review::Attack {
                time: 0.5,
                strength: 15.,
            },
        ];
        let mut audio: Vec<_> = (0..11025)
            .map(|i| (std::f32::consts::TAU * 440. * i as f32 / 11025.).sin() * 0.2)
            .collect();
        let count = |peaks: &[_], audio: &[_]| join_chord_tails(&raw, &[0.2], peaks, audio).len();
        assert_eq!(count(&peaks, &audio), 2);
        for x in &mut audio[5513..] {
            *x *= 3.;
        }
        assert_eq!(count(&peaks, &audio), 3);
        // A louder transient next to the initial pick must not inflate its strength.
        peaks[1].strength = 35.;
        let nearby = [
            review::Attack {
                time: 0.17,
                strength: 200.,
            },
            peaks[0].clone(),
            peaks[1].clone(),
        ];
        for x in &mut audio[5513..] {
            *x /= 3.;
        }
        assert_eq!(count(&nearby, &audio), 3);
    }

    #[test]
    fn early_bass_and_late_high_strings_share_one_pick() {
        let raw = vec![
            tone(0.36, 0.5, 45, 0.52),
            tone(0.41, 0.6, 52, 0.65),
            tone(0.43, 0.6, 67, 0.81),
        ];
        let mut notes: Vec<_> = raw.iter().map(|e| e.candidate.clone()).collect();
        group_strings(
            &mut notes,
            &[0.4],
            &raw,
            &[review::Attack {
                time: 0.4,
                strength: 1.,
            }],
        );
        assert!(notes.iter().all(|n| n.start == 0.4));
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
    fn fading_chord_crosses_model_windows_without_another_strum() {
        let boundary = super::super::pitch_frame_seconds(3 * 142);
        let mut raw = vec![
            tone(0.2, boundary, 57, 0.8),
            tone(0.21, 0.9, 64, 0.9),
            tone(boundary, boundary + 0.6, 57, 0.24),
            tone(boundary, boundary + 0.3, 69, 0.31),
        ];
        for e in &mut raw[2..] {
            e.source = PitchCandidateSource::InferredFrameRise;
            e.inferred_onset_score = 0.92;
        }
        for gain in [0.5, 0.05] {
            let audio: Vec<_> = (0..6 * 11025)
                .map(|i| {
                    let t = i as f32 / 11025.;
                    gain * (-0.55 * t).exp() * (std::f32::consts::TAU * 220. * t).sin()
                })
                .collect();
            let joined = join_chord_tails(&raw, &[0.2], &[], &audio);
            assert_eq!(joined.len(), 2);
            assert_eq!(joined[0].candidate.end, boundary + 0.6);
            assert_eq!(raw[0].candidate.end, boundary);

            let pick = review::Attack {
                time: boundary,
                strength: 1.,
            };
            assert_eq!(
                join_chord_tails(&raw, &[0.2, boundary], &[pick], &audio).len(),
                4
            );
            let mut reentry = audio.clone();
            for v in &mut reentry[(boundary * 11025.) as usize..] {
                *v *= 3.;
            }
            assert_eq!(join_chord_tails(&raw, &[0.2], &[], &reentry).len(), 4);
        }
    }

    #[test]
    fn muted_chord_rejects_weak_release_but_preserves_a_quiet_change_on_the_beat() {
        let mut raw = vec![
            tone(0.4, 0.69, 50, 0.9),
            tone(0.41, 0.69, 57, 0.85),
            tone(0.7, 0.9, 49, 0.22),
            tone(0.71, 0.86, 56, 0.24),
        ];
        let audio: Vec<_> = (0..11025)
            .map(|i| {
                let t = i as f32 / 11025.;
                let gain = if t < 0.7 { 0.4 } else { 0.04 };
                gain * (std::f32::consts::TAU * 220. * t).sin()
            })
            .collect();
        assert_eq!(join_chord_tails(&raw, &[], &[], &audio).len(), 2);
        assert_eq!(join_chord_tails(&raw[1..], &[], &[], &audio).len(), 3);
        assert_eq!(join_chord_tails(&raw, &[], &[], &audio[..7000]).len(), 4);
        let mut octave = raw.clone();
        octave[1].candidate.pitch = 62;
        assert_eq!(join_chord_tails(&octave, &[], &[], &audio).len(), 4);
        raw.insert(0, tone(0.1, 0.3, 50, 0.8));
        let beat = review::Attack {
            time: 0.66,
            strength: 1.,
        };
        assert_eq!(join_chord_tails(&raw, &[], &[beat], &audio).len(), 5);
    }

    #[test]
    fn late_strings_share_one_transient_unless_independently_attacked() {
        let mut raw = vec![
            tone(0.2, 0.5, 50, 0.9),
            tone(0.21, 0.6, 57, 0.85),
            tone(0.25, 0.55, 62, 0.35),
            tone(0.26, 0.5, 65, 0.4),
            tone(0.34, 0.65, 69, 0.45),
        ];
        let peaks = [0.2, 0.25, 0.34].map(|time| review::Attack { time, strength: 1. });
        let starts = |raw: &[PitchCandidateEvidence], peaks: &[_]| {
            let mut notes: Vec<_> = raw.iter().map(|e| e.candidate.clone()).collect();
            group_strings(&mut notes, &[], raw, peaks);
            notes.into_iter().map(|n| n.start).collect::<Vec<_>>()
        };
        assert_eq!(starts(&raw, &peaks[..1]), [0.2, 0.2, 0.2, 0.2, 0.34]);
        // With a second pick, the final weak string is 90 ms behind
        // that pick. It must never chain back to the first chord.
        assert_eq!(starts(&raw, &peaks[..2]), [0.2, 0.21, 0.25, 0.25, 0.25]);
        // A third distinct pick must keep all three attacks.
        assert_eq!(starts(&raw, &peaks), [0.2, 0.21, 0.25, 0.26, 0.34]);
        raw[3].onset_score = 0.9;
        assert_eq!(starts(&raw, &peaks[..1]), [0.2, 0.21, 0.25, 0.26, 0.34]);
    }

    #[test]
    fn close_octaves_share_a_stroke_but_repeated_and_separate_picks_do_not() {
        let mut raw = vec![tone(0.2, 0.45, 55, 0.65), tone(0.235, 0.51, 67, 0.62)];
        let last_start = |raw: &[PitchCandidateEvidence], peaks: &[_]| {
            let mut notes: Vec<_> = raw.iter().map(|e| e.candidate.clone()).collect();
            group_strings(&mut notes, &[], raw, peaks);
            notes[1].start
        };
        assert_eq!(last_start(&raw, &[]), 0.2);
        let peaks = [0.2, 0.235].map(|time| review::Attack { time, strength: 1. });
        assert_eq!(last_start(&raw, &peaks), 0.235);
        raw[1].candidate.pitch = 55;
        assert_eq!(last_start(&raw, &[]), 0.235);
        raw[1].candidate.pitch = 67;
        raw[0].candidate.end = 0.23;
        assert_eq!(last_start(&raw, &[]), 0.235);
    }

    #[test]
    fn weak_split_extends_a_chord_but_a_fresh_or_regular_pick_survives() {
        let mut raw = vec![
            tone(0.2, 0.5, 52, 0.8),
            tone(0.2, 0.9, 59, 0.8),
            tone(0.5, 0.8, 52, 0.55),
        ];
        raw[2].candidate.confidence = 0.42;
        let peaks = [
            review::Attack {
                time: 0.2,
                strength: 100.,
            },
            review::Attack {
                time: 0.5,
                strength: 15.,
            },
        ];
        let mut frames = [false; 120];
        let held = resolve_overlaps(&raw, &[], &peaks, &frames);
        assert_eq!(held.len(), 2);
        assert_eq!(held[0].candidate.end, 0.8);
        assert_eq!(raw[0].candidate.end, 0.5);
        assert_eq!(resolve_overlaps(&raw, &[0.5], &peaks, &frames).len(), 3);
        let mut run = peaks.to_vec();
        run.extend([0.72, 0.95].map(|time| review::Attack {
            time,
            strength: 96.,
        }));
        assert_eq!(resolve_overlaps(&raw, &[], &run, &frames).len(), 3);
        run[3].time = 1.04;
        assert_eq!(resolve_overlaps(&raw, &[], &run, &frames).len(), 2);
        frames[50] = true;
        assert_eq!(resolve_overlaps(&raw, &[], &peaks, &frames).len(), 3);
        frames[50] = false;
        raw.push(tone(0.8, 1., 52, 0.85));
        assert_eq!(resolve_overlaps(&raw, &[], &peaks, &frames).len(), 4);
    }
    #[test]
    fn treble_pick_over_a_sustained_chord() {
        let mut history = [[1.; 8]; 6];
        assert!(!fresh_attack(&history));
        history[5][7] = 3.;
        assert!(!fresh_attack(&history));
        history[5][6] = 3.;
        assert!(fresh_attack(&history));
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
            let (_, frames) = attacks(&pcm, &mut picks);
            assert!(has_attack(&frames, 1.6));
            assert_eq!(picks.len(), 2);
            for (p, t) in picks.iter().zip([0.2, 1.6]) {
                assert!((p - t).abs() < 0.025);
            }
        }
    }
}
