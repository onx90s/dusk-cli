// Rust, budget.rs, pi-coding-agent, native subagent request accounting.

use std::collections::BTreeMap;
use std::sync::Mutex;

use pi_ai::{Message, Model, Usage};

use super::{AgentSession, lock};

const TOOL_AND_SYSTEM_RESERVE: u64 = 1024;

#[derive(Default)]
pub(super) struct Budget(Mutex<BTreeMap<String, Spend>>);

#[derive(Default)]
struct Spend {
    actual: f64,
    reserved: f64,
}

struct Quote {
    input: f64,
    output_per_token: f64,
}

impl Budget {
    pub fn reserve_request(
        &self,
        session: &AgentSession,
        job: &str,
        messages: &[Message],
        output: u64,
        model: &Model,
    ) -> Result<u64, String> {
        let input = messages
            .iter()
            .map(crate::compaction::estimate_tokens)
            .sum::<u64>()
            .saturating_add(TOOL_AND_SYSTEM_RESERVE);
        let requested = input.saturating_add(output);
        if model.context_window > 0 && requested > model.context_window {
            return Err("Subagent reached its model's context budget. Resume with a shorter prompt.".into());
        }
        let Some(limit) = session.run_limits().max_cost else { return Ok(output) };
        let mut estimated = Usage { input, output: 1, ..Usage::default() };
        estimated.apply_cost(&model.cost);
        let quote = Quote { input: estimated.cost.input, output_per_token: estimated.cost.output };
        self.reserve(job, limit, || session.recorded_session_cost(), quote, output)
    }

    fn reserve(
        &self,
        job: &str,
        limit: f64,
        recorded: impl FnOnce() -> f64,
        quote: Quote,
        output: u64,
    ) -> Result<u64, String> {
        let mut ledger = lock(&self.0);
        let committed =
            ledger.iter().map(|(id, spend)| spend.actual + if id == job { 0.0 } else { spend.reserved }).sum::<f64>();
        let available = limit - recorded() - committed;
        let room = available - quote.input;
        let denied = || "Subagent reached the shared session cost budget".to_string();
        if available <= 0.0 || room < 0.0 {
            return Err(denied());
        }
        let allowed = if quote.output_per_token > 0.0 {
            output.min((room / quote.output_per_token).floor() as u64)
        } else {
            output
        };
        if allowed == 0 {
            return Err(denied());
        }
        ledger.entry(job.to_string()).or_default().reserved = quote.input + allowed as f64 * quote.output_per_token;
        Ok(allowed)
    }

    pub fn record_turn(&self, job: &str, usage: &Usage) {
        let mut ledger = lock(&self.0);
        let spend = ledger.entry(job.to_string()).or_default();
        spend.reserved = 0.0;
        spend.actual += usage.cost.total;
    }

    pub fn total_cost(&self, recorded: impl FnOnce() -> f64) -> f64 {
        let ledger = lock(&self.0);
        recorded() + ledger.values().map(|spend| spend.actual).sum::<f64>()
    }

    /// Move live usage into the transcript under the same lock used by reservations.
    pub fn finish<T, E>(&self, job: &str, persist: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        let mut ledger = lock(&self.0);
        let result = persist();
        if result.is_ok() {
            ledger.remove(job);
        } else if let Some(spend) = ledger.get_mut(job) {
            spend.reserved = 0.0;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinates_estimates_live_cost_and_persistence_across_workers() {
        let budget = Budget::default();
        let quote = || Quote { input: 1.0, output_per_token: 1.0 };
        assert_eq!(budget.reserve("a", 10.0, || 2.0, quote(), 5), Ok(5));
        assert_eq!(budget.reserve("b", 10.0, || 2.0, quote(), 5), Ok(1));
        assert!(budget.reserve("c", 10.0, || 2.0, quote(), 1).is_err());
        let mut usage = Usage { input: 1, output: 1, ..Usage::default() };
        usage.apply_cost(&pi_ai::ModelCost { input: 1_000_000.0, output: 1_000_000.0, ..Default::default() });
        budget.record_turn("a", &usage);
        assert_eq!(budget.total_cost(|| 2.0), 4.0);
        assert_eq!(budget.reserve("c", 10.0, || 2.0, quote(), 5), Ok(3));
        budget.finish("a", || Ok::<_, ()>(())).unwrap();
        assert_eq!(budget.total_cost(|| 4.0), 4.0);
        assert!(budget.reserve("a", 10.0, || 4.0, quote(), 1).is_err());
    }
}
