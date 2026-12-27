//! Изменение скорости без изменения тона (WSOLA): звук режется на короткие куски, которые
//! накладываются друг на друга в местах, где волна совпадает лучше всего.

pub struct Stretch {
    speed: f64,
    /// Половина куска: столько стереокадров выходит за шаг.
    half: usize,
    /// Насколько далеко искать лучшее совпадение.
    search: usize,
    input: Vec<f32>,
    /// Где по расписанию начинается следующий кусок (в кадрах от начала `input`).
    at: f64,
    /// Начало естественного продолжения предыдущего куска.
    tail: Option<usize>,
}

impl Stretch {
    pub fn new(speed: f32, rate: u32) -> Stretch {
        let half = rate as usize / 50;
        Stretch { speed: speed as f64, half, search: half / 2, input: Vec::new(), at: 0.0, tail: None }
    }

    /// Забирает `pending` целиком и дописывает готовое в `out`. `last` — больше звука не будет.
    pub fn run(&mut self, pending: &mut Vec<f32>, last: bool, out: &mut Vec<f32>) {
        self.input.append(pending);
        let frames = self.input.len() / 2;
        while self.at as usize + self.search + self.half * 2 <= frames {
            let at = self.at as usize;
            match self.tail {
                None => {
                    out.extend_from_slice(&self.input[at * 2..(at + self.half) * 2]);
                    self.tail = Some(at + self.half);
                }
                Some(tail) => {
                    let best = self.best(tail, at);
                    for i in 0..self.half {
                        let k = i as f32 / self.half as f32;
                        for c in 0..2 {
                            out.push(self.input[(tail + i) * 2 + c] * (1.0 - k) + self.input[(best + i) * 2 + c] * k);
                        }
                    }
                    self.tail = Some(best + self.half);
                }
            }
            self.at += self.half as f64 * self.speed;
        }
        if last {
            if let Some(tail) = self.tail.take() {
                out.extend_from_slice(&self.input[tail * 2..]);
            } else {
                out.append(&mut self.input);
            }
            self.input.clear();
            self.at = 0.0;
            return;
        }
        // Пройденное больше не понадобится.
        let keep = (self.at as usize).saturating_sub(self.search).min(self.tail.unwrap_or(0)).min(frames);
        self.input.drain(..keep * 2);
        self.at -= keep as f64;
        self.tail = self.tail.map(|t| t - keep);
    }

    /// Место рядом с `at`, где волна лучше всего продолжает `tail`.
    fn best(&self, tail: usize, at: usize) -> usize {
        let mono = |i: usize| self.input[i * 2] + self.input[i * 2 + 1];
        let mut best = (f32::MIN, at);
        for start in at.saturating_sub(self.search)..=at + self.search {
            let (mut cross, mut power) = (0.0, 1e-9);
            for i in (0..self.half).step_by(4) {
                let (a, b) = (mono(tail + i), mono(start + i));
                cross += a * b;
                power += b * b;
            }
            let score = cross / f32::sqrt(power);
            if score > best.0 {
                best = (score, start);
            }
        }
        best.1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_pitch_changes_length() {
        let rate = 44_100;
        let tone: Vec<f32> = (0..rate * 4)
            .flat_map(|i| [(i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 0.5; 2])
            .collect();
        for speed in [0.5, 0.75, 1.25, 1.5, 2.0] {
            let (mut s, mut out) = (Stretch::new(speed, rate as u32), Vec::new());
            // Куски неровные, как у настоящих декодеров.
            for (i, part) in tone.chunks(2 * 1152).enumerate() {
                s.run(&mut part.to_vec(), (i + 1) * 2 * 1152 >= tone.len(), &mut out);
            }
            let secs = out.len() as f64 / 2.0 / rate as f64;
            assert!((secs - 4.0 / speed as f64).abs() < 0.08, "скорость {speed}: {secs} с");
            let left: Vec<f32> = out.iter().step_by(2).copied().collect();
            let freq = left.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count() as f64 / secs;
            assert!((freq - 440.0).abs() < 6.0, "скорость {speed}: тон {freq}");
            // Нет щелчков: соседние отсчёты отличаются не сильнее, чем в исходном тоне.
            let jump = left.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max);
            assert!(jump < 0.045, "скорость {speed}: скачок {jump}");
        }
    }

    #[test]
    fn shorter_than_one_chunk() {
        let mut out = Vec::new();
        Stretch::new(2.0, 48_000).run(&mut vec![0.1; 200], true, &mut out);
        assert_eq!(out.len(), 200);
    }
}
