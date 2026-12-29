//! Times, and what is said of them.

use std::time::Duration;

#[derive(Default)]
pub struct Times(Vec<Duration>);

impl Times {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn took(&mut self, took: Duration) {
        self.0.push(took);
    }

    pub fn add(&mut self, more: Self) {
        self.0.extend(more.0);
    }

    /// How many a second there are, one after the other.
    pub fn per_second(&self) -> f64 {
        self.len() as f64 / self.0.iter().sum::<Duration>().as_secs_f64()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// The least of them that `part` of all are no longer than.
    fn at(&self, part: f64) -> Option<f64> {
        let mut sorted = self.0.clone();
        sorted.sort_unstable();
        let at = (sorted.len() as f64 * part).ceil() as usize;
        let took = sorted.get(at.saturating_sub(1))?;
        Some((took.as_secs_f64() * 1e6).round() / 1e3)
    }

    /// The middle one, or none of no time.
    pub fn median(&self) -> Duration {
        Duration::from_secs_f64(self.at(0.5).unwrap_or(0.0) / 1e3)
    }

    pub fn said(&self) -> serde_json::Value {
        serde_json::json!({
            "median": self.at(0.5),
            "p99": self.at(0.99),
            "least": self.at(0.0),
            "most": self.at(1.0),
            "of": self.len(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_of_the_times_is_no_longer_than_what_is_said() {
        let mut times = Times::new();
        assert_eq!(times.at(0.5), None);
        for ms in (1..=200).rev() {
            times.took(Duration::from_millis(ms));
        }
        assert_eq!(times.at(0.0), Some(1.0));
        assert_eq!(times.at(0.5), Some(100.0));
        assert_eq!(times.at(0.99), Some(198.0));
        assert_eq!(times.at(1.0), Some(200.0));
    }
}
