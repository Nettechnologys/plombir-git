//! What makes two `concurrency.group` names one group (card_e7e839ab9027).
//!
//! `Deploy` and `deploy` are one group, as on GitHub. A database folds letters
//! its own way — SQLite only the ASCII ones, MySQL by a collation that joins
//! more than case — so the question is answered here, once, and the databases
//! compare the answer: a digest, which reads the same in every collation. Every
//! place that asks whose turn it is compares this key and nothing else.

use std::fmt::Write;

use sha2::{Digest, Sha256};

/// The same for two names exactly when they are one group.
pub fn concurrency_key(group: &str) -> String {
    let digest = Sha256::digest(group.to_lowercase().as_bytes());
    let mut key = String::with_capacity(digest.len() * 2);
    for byte in digest {
        write!(&mut key, "{byte:02x}").expect("writing hex to a String cannot fail");
    }
    key
}

#[cfg(test)]
mod tests {
    use super::concurrency_key;

    #[test]
    fn only_the_case_of_a_name_does_not_count() {
        assert_eq!(concurrency_key("Deploy"), concurrency_key("deploy"));
        assert_eq!(concurrency_key("Деплой"), concurrency_key("деплой"));
        // Names a collation takes for one.
        for (one, another) in [("e\u{301}", "é"), ("deploy ", "deploy"), ("é", "e")] {
            assert_ne!(concurrency_key(one), concurrency_key(another));
        }
        assert_eq!(concurrency_key("any").len(), 64);
    }
}
