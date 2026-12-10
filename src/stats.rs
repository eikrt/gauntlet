use crate::client::Outcome;

/// Min / median / max of a sample.
#[derive(Debug, Clone, Copy)]
pub struct Spread {
    pub min: f64,
    pub median: f64,
    pub max: f64,
}

impl Spread {
    pub fn of(mut values: Vec<f64>) -> Option<Spread> {
        if values.is_empty() {
            return None;
        }
        values.sort_by(f64::total_cmp);
        let n = values.len();
        let median = if n % 2 == 1 { values[n / 2] } else { (values[n / 2 - 1] + values[n / 2]) / 2.0 };
        Some(Spread { min: values[0], median, max: values[n - 1] })
    }

    /// `1.20/1.50/2.03` (min/median/max) with `prec` decimals.
    pub fn fmt(&self, prec: usize) -> String {
        format!("{:.p$}/{:.p$}/{:.p$}", self.min, self.median, self.max, p = prec)
    }
}

/// Timing spreads over completed runs.
pub struct Summary {
    pub elapsed: Option<Spread>,
    pub ttft: Option<Spread>,
    pub tokens_per_sec: Option<Spread>,
    pub completion_tokens: Option<Spread>,
}

pub fn summarize<'a>(outcomes: impl Iterator<Item = &'a Outcome> + Clone) -> Summary {
    let collect = |f: &dyn Fn(&Outcome) -> Option<f64>| Spread::of(outcomes.clone().filter_map(f).collect());
    Summary {
        elapsed: collect(&|o| Some(o.elapsed.as_secs_f64())),
        ttft: collect(&|o| o.ttft.map(|d| d.as_secs_f64())),
        tokens_per_sec: collect(&|o| o.tokens_per_sec),
        completion_tokens: collect(&|o| o.usage.as_ref().map(|u| u.completion as f64)),
    }
}

impl Summary {
    /// One line, e.g. `time 1.2/1.5/2.0s  ttft 0.40/0.41/0.45s  tok/s 41.0/42.5/43.1  tokens 80/89/120`.
    pub fn line(&self) -> String {
        let mut parts = Vec::new();
        if let Some(s) = self.elapsed {
            parts.push(format!("time {}s", s.fmt(2)));
        }
        if let Some(s) = self.ttft {
            parts.push(format!("ttft {}s", s.fmt(2)));
        }
        if let Some(s) = self.tokens_per_sec {
            parts.push(format!("tok/s {}", s.fmt(1)));
        }
        if let Some(s) = self.completion_tokens {
            parts.push(format!("tokens {}", s.fmt(0)));
        }
        parts.join("  ")
    }
}
