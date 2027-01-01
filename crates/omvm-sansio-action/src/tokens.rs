use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write;
use std::time::Instant;

/// Exit statuses kept for clients that have not asked for them yet.
const KEPT_STATUSES: usize = 64;
/// Guest cancellations kept for requests not yet started.
const KEPT_CANCELS: usize = 64;

/// A token is reserved until its status is taken or ages out. T is the host's
/// handle for cancelling a running action.
pub struct Tokens<T> {
    open: BTreeMap<String, Open<T>>,
    /// Unclaimed exit statuses, oldest first.
    finished: VecDeque<(String, i32)>,
    /// Guest cancellations received before start, paired with their expiry.
    early: VecDeque<(String, Instant)>,
}

enum Open<T> {
    Reserved,
    Running { name: String, control: T },
}

impl<T> Default for Tokens<T> {
    fn default() -> Self {
        Self {
            open: BTreeMap::new(),
            finished: VecDeque::new(),
            early: VecDeque::new(),
        }
    }
}

impl<T> Tokens<T> {
    pub fn reserve(&mut self, token: &str) -> bool {
        if self.open.contains_key(token) || self.finished.iter().any(|(id, _)| id == token) {
            return false;
        }
        self.open.insert(token.to_owned(), Open::Reserved);
        true
    }

    pub fn start(&mut self, token: &str, name: String, control: T) {
        self.open
            .insert(token.to_owned(), Open::Running { name, control });
    }

    /// Guest cancellations can arrive before the request. Keep them until `expires`.
    pub fn cancel(&mut self, token: &str, expires: Option<Instant>) -> Option<&T> {
        if let Some(Open::Running { control, .. }) = self.open.get(token) {
            return Some(control);
        }
        if let Some(expires) = expires
            && !self.finished.iter().any(|(id, _)| id == token)
        {
            // Repeated cancellations must not outlive the request.
            self.early.retain(|(id, _)| id != token);
            push_bounded(&mut self.early, (token.to_owned(), expires), KEPT_CANCELS);
        }
        None
    }

    pub fn take_cancel(&mut self, token: &str, now: Instant) -> bool {
        let Some(i) = self.early.iter().position(|(id, _)| id == token) else {
            return false;
        };
        self.early
            .remove(i)
            .is_some_and(|(_, expires)| now < expires)
    }

    pub fn list(&self) -> String {
        let mut text = String::new();
        for (token, open) in &self.open {
            if let Open::Running { name, .. } = open {
                writeln!(text, "{token}\t{name}").unwrap();
            }
        }
        text
    }

    pub fn put(&mut self, token: String, code: i32) {
        self.open.remove(&token);
        self.early.retain(|(id, _)| id != &token);
        push_bounded(&mut self.finished, (token, code), KEPT_STATUSES);
    }

    pub fn take(&mut self, token: &str) -> Option<i32> {
        let at = self.finished.iter().position(|(id, _)| id == token)?;
        self.finished.remove(at).map(|(_, code)| code)
    }
}

/// Appends `item`, dropping the oldest items beyond `limit`.
fn push_bounded<T>(queue: &mut VecDeque<T>, item: T, limit: usize) {
    queue.push_back(item);
    if queue.len() > limit {
        queue.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_request_owns_the_token_until_its_status_is_taken() {
        let mut requests = Tokens::<()>::default();
        assert!(requests.reserve("t"));
        assert!(!requests.reserve("t"));
        requests.put("t".into(), 7);
        assert!(!requests.reserve("t"));
        assert_eq!(requests.take("t"), Some(7));
        assert!(requests.reserve("t"));
    }

    #[test]
    fn only_the_newest_statuses_are_kept() {
        let mut requests = Tokens::<()>::default();
        for i in 0..=KEPT_STATUSES {
            requests.put(i.to_string(), 1);
        }
        assert_eq!(requests.take("0"), None);
        assert_eq!(requests.take("1"), Some(1));
    }

    #[test]
    fn early_cancels_are_bounded_and_expire() {
        let mut tokens = Tokens::<()>::default();
        let now = Instant::now();
        let expires = now + std::time::Duration::from_secs(1);
        for i in 0..=KEPT_CANCELS {
            tokens.cancel(&i.to_string(), Some(expires));
        }
        assert!(!tokens.take_cancel("0", now));
        assert!(tokens.take_cancel("1", now));
        assert!(!tokens.take_cancel("1", now));
        assert!(!tokens.take_cancel("2", expires));
    }

    #[test]
    fn repeated_early_cancels_do_not_leak_into_token_reuse() {
        let mut tokens = Tokens::<()>::default();
        let now = Instant::now();
        tokens.cancel("t", Some(now + std::time::Duration::from_secs(1)));
        tokens.cancel("t", Some(now + std::time::Duration::from_secs(1)));
        assert!(tokens.take_cancel("t", now));
        assert!(!tokens.take_cancel("t", now));
        assert!(tokens.reserve("t"));
        let expires = Some(now + std::time::Duration::from_secs(1));
        tokens.cancel("t", expires);
        tokens.put("t".into(), 1);
        tokens.cancel("t", expires);
        assert_eq!(tokens.take("t"), Some(1));
        assert!(tokens.reserve("t"));
        assert!(!tokens.take_cancel("t", now));
    }
}
