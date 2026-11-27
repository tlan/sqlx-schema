//! Collecting every problem a check finds, so all of them are reported at
//! once instead of one per run.

use std::fmt;

/// Problems found while checking something, in the order they were found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Problems {
    list: Vec<String>,
}

impl Problems {
    /// No problems yet.
    pub fn new() -> Self {
        Problems::default()
    }

    /// Record one problem.
    pub fn push(&mut self, problem: impl Into<String>) {
        self.list.push(problem.into());
    }

    /// Record several problems.
    pub fn extend(&mut self, problems: impl IntoIterator<Item = String>) {
        self.list.extend(problems);
    }

    /// Record `problems` found in a part of the whole, each prefixed with
    /// `context` (e.g. `migration r1_0001_create_person`).
    pub fn extend_in(&mut self, context: &str, problems: impl IntoIterator<Item = String>) {
        self.list.extend(problems.into_iter().map(|problem| format!("{context}: {problem}")));
    }

    /// How many problems were recorded.
    pub fn len(&self) -> usize {
        self.list.len()
    }

    /// Whether nothing was recorded.
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// The problems, in order.
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.list.iter().map(String::as_str)
    }

    /// The problems as a list.
    pub fn into_vec(self) -> Vec<String> {
        self.list
    }

    /// `Ok(value)` when nothing was recorded, else the error `to_error`
    /// makes from the problems.
    pub fn into_result<Value, Failure>(
        self,
        value: Value,
        to_error: impl FnOnce(Vec<String>) -> Failure,
    ) -> Result<Value, Failure> {
        if self.list.is_empty() { Ok(value) } else { Err(to_error(self.list)) }
    }
}

impl fmt::Display for Problems {
    /// One problem per line.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for problem in &self.list {
            writeln!(formatter, "  - {problem}")?;
        }
        Ok(())
    }
}

impl From<Vec<String>> for Problems {
    fn from(list: Vec<String>) -> Self {
        Problems { list }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_and_converts() {
        let mut problems = Problems::new();
        assert_eq!(problems.clone().into_result(1, |_| "error"), Ok(1));
        problems.push("first");
        problems.extend_in("migration a", ["second".to_owned()]);
        assert_eq!(problems.iter().collect::<Vec<_>>(), ["first", "migration a: second"]);
        assert_eq!(problems.to_string(), "  - first\n  - migration a: second\n");
        assert_eq!(problems.into_result(1, |list| list.len()), Err(2));
    }
}
