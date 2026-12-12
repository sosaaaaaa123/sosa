//! Pitch shifting **a latenza zero** per la modalita' Low Latency (per
//! registrare con il plugin acceso senza sentire ritardi).
//!
//! La voce viene letta da una "testina" che scorre sul segnale appena
//! arrivato a velocita' diversa: piu' veloce = nota piu' acuta, piu' lenta =
//! piu' grave (come un nastro, ma solo di pochi millesimi). La testina non
//! puo' superare il presente ne' restare troppo indietro: quando serve salta
//! di un ciclo esatto della voce (un periodo) avanti o indietro, scegliendo
//! il punto in cui la forma d'onda combacia, con una dissolvenza breve. Il
//! ciclo nuovo e' quasi identico a quello vecchio, quindi il salto non si
//! sente.
//!
//! Il ritardo resta tra 3 campioni e un periodo della voce (in media 2-5 ms),
//! e il plugin dichiara al DAW latenza zero. La testina sposta le formanti
//! insieme alla nota: dopo, il filtro di `timbre.rs` le riporta al loro
//! posto (come fa HQ) e applica il comando Formant.

use crate::vocoder::GrainPitch;
use crate::MAX_CHANNELS;

pub struct DelayShifter {
    channels: usize,
    sample_rate: f32,
    buffers: Vec<Vec<f32>>,
    mask: usize,
    /// Indice (assoluto) dell'ultimo campione scritto.
    newest: u64,
    started: bool,
    /// Posizione (assoluta, frazionaria) della testina principale.
    read: f64,
    /// Seconda testina, durante una dissolvenza.
    fade_from: f64,
    fade_left: usize,
    fade_len: usize,
    countdown: usize,
    hop: usize,
    pitch: GrainPitch,
    /// Rapporto di velocita' della testina, cambiato con dolcezza campione per campione.
    ratio: f64,
    smoothing: f64,
    /// Ritardo "di riposo" della testina (campioni): 3 in Low Latency, la
    /// latenza di HQ in HQ (vedi [`DelayShifter::with_lookahead`]).
    base: f64,
    /// HQ: quanto la testina puo' allontanarsi dal ritardo di riposo, avanti
    /// o indietro, prima di saltare (campioni). 0 = regole della Low Latency.
    slack: f64,
    /// HQ: inviluppo dei picchi della voce (per riconoscere le pause).
    peak: f32,
    peak_decay: f32,
}

impl DelayShifter {
    /// Ritardo minimo della testina (campioni): serve all'interpolazione.
    const MIN_DELAY: f64 = 3.0;
    /// Ogni quanti campioni chiedere di nuovo l'intonazione (~0,7 ms).
    const HOP_S: f32 = 0.0007;

    pub fn new(channels: usize, sample_rate: f32, max_period: usize) -> Self {
        Self::with_lookahead(channels, sample_rate, max_period, 0, 0.0)
    }

    /// Testina per HQ: la voce arriva subito, ma la testina legge `lookahead`
    /// campioni nel passato e puo' spostarsi di `slack_s` secondi avanti o
    /// indietro prima di dover saltare. In Low Latency la testina ha solo
    /// ~1 periodo di spazio e salta di un ciclo ~5 volte al secondo: ogni
    /// salto e' una dissolvenza tra due cicli quasi uguali, che sugli acuti
    /// fa un piccolo "phasing". Con piu' spazio (e salti di piu' cicli) i
    /// salti diventano molto piu' rari, e quasi tutti cadono nelle
    /// consonanti e nelle pause, dove la testina torna al suo posto senza
    /// che si senta.
    pub fn with_lookahead(channels: usize, sample_rate: f32, max_period: usize, lookahead: usize, slack_s: f32) -> Self {
        let channels = channels.clamp(1, MAX_CHANNELS);
        let slack = (slack_s * sample_rate).max(0.0) as f64;
        let len = (8 * max_period + lookahead + 2 * slack as usize + 4096).next_power_of_two();
        Self {
            channels,
            sample_rate,
            buffers: vec![vec![0.0; len]; channels],
            mask: len - 1,
            newest: 0,
            started: false,
            read: 0.0,
            fade_from: 0.0,
            fade_left: 0,
            fade_len: 1,
            countdown: 1,
            hop: ((sample_rate * Self::HOP_S) as usize).max(8),
            pitch: GrainPitch { period: 0.0, ratio: 1.0, voiced: false, formant: 1.0 },
            ratio: 1.0,
            // (Raccordo provato a 1,5 ms: intonazione meno pronta, nessun vantaggio.)
            smoothing: 1.0,
            base: (lookahead as f64).max(Self::MIN_DELAY),
            slack,
            peak: 0.0,
            peak_decay: (-1.0 / sample_rate.max(1.0)).exp(),
        }
    }

    /// Latenza dichiarata al DAW.
    pub fn latency(&self) -> usize {
        0
    }

    pub fn reset(&mut self) {
        for b in &mut self.buffers {
            b.fill(0.0);
        }
        self.newest = 0;
        self.started = false;
        self.read = 0.0;
        self.fade_left = 0;
        self.countdown = 1;
        self.pitch = GrainPitch { period: 0.0, ratio: 1.0, voiced: false, formant: 1.0 };
        self.ratio = 1.0;
        self.peak = 0.0;
    }

    /// Rapporto di velocita' attuale della testina (= di quanto sposta la
    /// nota, e con lei le formanti).
    pub fn current_ratio(&self) -> f64 {
        self.ratio
    }

    /// Ritardo attuale della testina (campioni).
    pub fn delay(&self) -> f64 {
        self.newest as f64 - self.read
    }

    #[inline]
    fn sample(buffer: &[f32], mask: usize, pos: f64) -> f32 {
        // Interpolazione di Hermite a 4 punti.
        let i = pos.floor();
        let t = (pos - i) as f32;
        let i = i as i64;
        let at = |k: i64| buffer[(k as usize) & mask];
        let (y0, y1, y2, y3) = (at(i - 1), at(i), at(i + 1), at(i + 2));
        let c1 = 0.5 * (y2 - y0);
        let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
        let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
        ((c3 * t + c2) * t + c1) * t + y1
    }

    /// Correlazione normalizzata tra i `w` campioni che finiscono in `a` e in `b`.
    fn similarity(&self, a: i64, b: i64, w: usize) -> f32 {
        let buf = &self.buffers[0];
        let (mut ab, mut aa, mut bb) = (0.0f32, 0.0f32, 0.0f32);
        for k in 0..w as i64 {
            let x = buf[((a - k) as usize) & self.mask];
            let y = buf[((b - k) as usize) & self.mask];
            ab += x * y;
            aa += x * x;
            bb += y * y;
        }
        ab / (aa * bb).sqrt().max(1e-12)
    }

    /// Il salto (in campioni) vicino a un periodo dove la forma d'onda combacia meglio.
    fn best_jump(&self, period: f32, forward: bool, limit: f64) -> f64 {
        let w = (period as usize).clamp(16, (0.012 * self.sample_rate) as usize);
        let here = self.read.floor() as i64;
        let lo = (period * 0.85).round() as i64;
        let hi = ((period * 1.15).round() as i64).min(limit.floor() as i64);
        if hi < lo {
            return period.round().min(limit as f32).max(1.0) as f64;
        }
        let mut best = (period.round() as i64).clamp(lo, hi);
        let mut best_score = f32::MIN;
        let mut j = lo;
        while j <= hi {
            let other = if forward { here + j } else { here - j };
            let score = self.similarity(here, other, w);
            if score > best_score {
                best_score = score;
                best = j;
            }
            j += 1;
        }
        best as f64
    }

    #[inline]
    pub fn process<F>(&mut self, input: &[f32], output: &mut [f32], mut pitch_at: F)
    where
        F: FnMut(f64) -> GrainPitch,
    {
        if self.started {
            self.newest += 1;
        } else {
            self.started = true;
            self.read = self.newest as f64 - self.base;
        }
        let index = self.newest as usize & self.mask;
        for ch in 0..self.channels {
            self.buffers[ch][index] = input.get(ch).copied().unwrap_or(0.0);
        }
        if self.slack > 0.0 {
            self.peak = (self.peak * self.peak_decay).max(self.buffers[0][index].abs());
        }

        self.countdown -= 1;
        if self.countdown == 0 {
            self.countdown = self.hop;
            // Il punto della voce che la testina sta leggendo.
            self.pitch = pitch_at(self.read);
        }
        let voiced = self.pitch.voiced && self.pitch.period > 1.0;
        let target = if voiced { self.pitch.ratio.clamp(0.5, 2.0) as f64 } else { 1.0 };
        // Niente gradini ogni volta che arriva un rapporto nuovo (~1,5 ms di raccordo).
        self.ratio += (target - self.ratio) * self.smoothing;
        let ratio = self.ratio;
        let period = if voiced { self.pitch.period } else { 0.008 * self.sample_rate };
        let newest = self.newest as f64;

        if self.fade_left == 0 && self.slack > 0.0 {
            self.move_within_window(voiced, period, ratio, newest);
        } else if self.fade_left == 0 {
            let delay = newest - self.read;
            let fade = if voiced {
                (period as usize).clamp(48, (0.010 * self.sample_rate) as usize)
            } else {
                (0.004 * self.sample_rate) as usize
            };
            let shrink = fade as f64 * (ratio - 1.0).max(0.0);
            if delay - shrink < Self::MIN_DELAY + 1.0 && ratio > 1.0 {
                // La testina sta raggiungendo il presente: torna indietro di un ciclo.
                let jump = self.best_jump(period, false, period as f64 * 1.15);
                self.start_fade(self.read - jump, fade);
            } else if voiced && delay > Self::MIN_DELAY + 1.5 * period as f64 + shrink {
                // Troppo indietro (voce piu' grave, o ritardo accumulato): avanti di un ciclo.
                let limit = delay - Self::MIN_DELAY - shrink - 1.0;
                let jump = self.best_jump(period, true, limit);
                self.start_fade(self.read + jump, fade);
            } else if !voiced && delay > Self::MIN_DELAY + 0.003 * self.sample_rate as f64 {
                // Nelle consonanti e nei silenzi si torna al ritardo minimo.
                self.start_fade(newest - Self::MIN_DELAY, fade);
            }
        }

        // Le testine non possono superare il presente.
        let limit = newest - 2.0;
        self.read = self.read.min(limit);
        let gain = if self.fade_left > 0 {
            self.fade_from = self.fade_from.min(limit);
            let g = 1.0 - self.fade_left as f32 / self.fade_len as f32;
            // Dissolvenza a potenza costante "morbida" (i cicli sono simili).
            0.5 - 0.5 * (std::f32::consts::PI * g).cos()
        } else {
            1.0
        };
        for ch in 0..self.channels {
            let buf = &self.buffers[ch];
            let main = Self::sample(buf, self.mask, self.read);
            let value = if self.fade_left > 0 {
                let old = Self::sample(buf, self.mask, self.fade_from);
                old * (1.0 - gain) + main * gain
            } else {
                main
            };
            if let Some(o) = output.get_mut(ch) {
                *o = value;
            }
        }
        self.read += ratio;
        if self.fade_left > 0 {
            self.fade_from += ratio;
            self.fade_left -= 1;
        }
    }

    /// HQ: salti solo quando la testina esce dal suo spazio; si salta di piu'
    /// cicli, per finire dall'altra parte dello spazio (cosi' il prossimo
    /// salto arriva il piu' tardi possibile). Nelle consonanti e nelle pause
    /// la testina torna al ritardo di riposo.
    fn move_within_window(&mut self, voiced: bool, period: f32, ratio: f64, newest: f64) {
        let delay = newest - self.read;
        if !voiced {
            // La testina torna al suo posto solo nelle pause (silenzio sia dove
            // e' sia dove arriva): saltare in una consonante la ripeterebbe o
            // ne taglierebbe un pezzo (un attacco "doppio", un clic). Nelle
            // consonanti resta dov'e': ha ancora spazio.
            if (delay - self.base).abs() > 0.002 * self.sample_rate as f64 {
                let target = newest - self.base;
                if self.quiet(self.read) && self.quiet(target) {
                    self.start_fade(target, (0.004 * self.sample_rate) as usize);
                }
            }
            return;
        }
        let fade = (period as usize).clamp(48, (0.010 * self.sample_rate) as usize);
        // Durante la dissolvenza la testina continua a muoversi.
        let drift = fade as f64 * (ratio - 1.0);
        let (lo, hi) = (self.base - self.slack, self.base + self.slack);
        let land = 0.7 * self.slack;
        if delay - drift < lo {
            // Troppo vicina al presente: indietro di qualche ciclo.
            let want = self.base + land - delay;
            let jump = self.best_multi_jump(period, false, want, f64::MAX);
            self.start_fade(self.read - jump, fade);
        } else if delay - drift > hi {
            // Troppo indietro: avanti di qualche ciclo.
            let want = delay - (self.base - land);
            let limit = delay - Self::MIN_DELAY - drift.abs() - 2.0;
            let jump = self.best_multi_jump(period, true, want, limit);
            self.start_fade(self.read + jump, fade);
        }
    }

    /// Pausa: nei 10 ms intorno a `pos` la voce resta 40 dB sotto i suoi picchi recenti.
    fn quiet(&self, pos: f64) -> bool {
        let half = (0.005 * self.sample_rate) as i64;
        let c = pos.floor() as i64;
        let limit = (self.peak * 0.01).max(1e-5);
        let buf = &self.buffers[0];
        (c - half..=c + half).all(|k| k > self.newest as i64 || buf[(k as usize) & self.mask].abs() < limit)
    }

    /// Salto di circa `want` campioni, fatto di cicli interi: il numero di
    /// cicli piu' vicino, e intorno a quello il punto dove la forma d'onda
    /// combacia meglio.
    fn best_multi_jump(&self, period: f32, forward: bool, want: f64, limit: f64) -> f64 {
        let p = period.max(1.0) as f64;
        let mut k = (want / p).round().max(1.0);
        while k > 1.0 && k * p * 1.15 > limit {
            k -= 1.0;
        }
        let w = (period as usize).clamp(16, (0.012 * self.sample_rate) as usize);
        let here = self.read.floor() as i64;
        let lo = (k * p - 0.15 * p).round().max(1.0) as i64;
        let hi = ((k * p + 0.15 * p).round()).min(limit.floor()) as i64;
        if hi < lo {
            return (k * p).round().min(limit).max(1.0);
        }
        let mut best = ((k * p).round() as i64).clamp(lo, hi);
        let mut best_score = f32::MIN;
        for j in lo..=hi {
            let other = if forward { here + j } else { here - j };
            let score = self.similarity(here, other, w);
            if score > best_score {
                best_score = score;
                best = j;
            }
        }
        best as f64
    }

    fn start_fade(&mut self, new_read: f64, len: usize) {
        self.fade_from = self.read;
        self.read = new_read;
        self.fade_len = len.max(1);
        self.fade_left = self.fade_len;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    fn tone(sr: f32, f0: f32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| {
                let t = i as f32 / sr;
                (1..6).map(|h| (TAU * f0 * h as f32 * t).sin() / h as f32).sum::<f32>() * 0.3
            })
            .collect()
    }

    fn period_of(x: &[f32], lo: usize, hi: usize) -> usize {
        (lo..hi)
            .max_by(|&a, &b| {
                let s = |lag: usize| x[..x.len() - hi].iter().zip(&x[lag..]).map(|(a, b)| a * b).sum::<f32>();
                s(a).partial_cmp(&s(b)).unwrap()
            })
            .unwrap()
    }

    #[test]
    fn shifts_pitch_with_tiny_delay() {
        let sr = 48000.0;
        let f0 = 150.0;
        let input = tone(sr, f0, 48000);
        for ratio in [1.06f32, 0.94] {
            let mut z = DelayShifter::new(1, sr, 800);
            let pitch = GrainPitch { period: sr / f0, ratio, voiced: true, formant: 1.0 };
            let mut out = Vec::new();
            let mut max_delay = 0.0f64;
            for &x in &input {
                let mut o = [0.0];
                z.process(&[x], &mut o, |_| pitch);
                out.push(o[0]);
                max_delay = max_delay.max(z.delay());
            }
            let p = period_of(&out[20000..40000], 250, 380);
            let expected = sr / (f0 * ratio);
            assert!((p as f32 - expected).abs() <= 2.0, "ratio {ratio}: periodo {p} invece di {expected}");
            // Il ritardo resta sotto un periodo e mezzo (+ dissolvenza).
            assert!(max_delay < 2.0 * (sr / f0) as f64, "ritardo massimo {max_delay}");
        }
    }

    #[test]
    fn hq_head_jumps_rarely_and_stays_in_its_window() {
        // HQ: la testina legge 64 ms nel passato con 12 ms di spazio per parte.
        // Nota alzata del 3%: in Low Latency la testina salta di un ciclo ~7
        // volte al secondo (ogni salto e' una dissolvenza: un filo di
        // "phasing" sugli acuti); in HQ deve saltare al massimo ~2 volte al
        // secondo, restando sempre nel suo spazio, e con la nota giusta.
        let sr = 48000.0;
        let f0 = 220.0;
        let input = tone(sr, f0, 96000);
        let pitch = GrainPitch { period: sr / f0, ratio: 1.03, voiced: true, formant: 1.0 };
        let count_jumps = |z: &mut DelayShifter, lo: f64, hi: f64| {
            let mut out = Vec::new();
            let (mut jumps, mut last) = (0, z.delay());
            for (i, &x) in input.iter().enumerate() {
                let mut o = [0.0];
                z.process(&[x], &mut o, |_| pitch);
                out.push(o[0]);
                let d = z.delay();
                if i > 1 && (d - last).abs() > 20.0 {
                    jumps += 1;
                }
                if i > 4800 {
                    assert!(d >= lo && d <= hi, "ritardo {d} fuori dallo spazio ({lo}..{hi})");
                }
                last = d;
            }
            (jumps, out)
        };
        let mut ll = DelayShifter::new(1, sr, 800);
        let (ll_jumps, _) = count_jumps(&mut ll, 0.0, 2.0 * (sr / f0) as f64);
        let mut hq = DelayShifter::with_lookahead(1, sr, 800, 3072, 0.012);
        let slack = 0.012 * sr as f64;
        let (hq_jumps, out) = count_jumps(&mut hq, 3072.0 - slack - 300.0, 3072.0 + slack + 300.0);
        assert!(ll_jumps >= 10, "Low Latency: {ll_jumps} salti (il confronto non vale)");
        assert!(hq_jumps <= 4, "HQ: {hq_jumps} salti in 2 s (Low Latency {ll_jumps})");
        let p = period_of(&out[20000..60000], 180, 240);
        let expected = sr / (f0 * 1.03);
        assert!((p as f32 - expected).abs() <= 1.5, "HQ: periodo {p} invece di {expected}");
    }

    #[test]
    fn unvoiced_passes_with_three_samples_of_delay() {
        let sr = 48000.0;
        let input: Vec<f32> = (0..5000).map(|i| (i as f32 * 0.37).sin()).collect();
        let mut z = DelayShifter::new(1, sr, 800);
        let mut out = Vec::new();
        for &x in &input {
            let mut o = [0.0];
            z.process(&[x], &mut o, |_| GrainPitch { period: 0.0, ratio: 1.0, voiced: false, formant: 1.0 });
            out.push(o[0]);
        }
        for i in 100..input.len() {
            assert!((out[i] - input[i - 3]).abs() < 1e-3, "campione {i}");
        }
    }
}
