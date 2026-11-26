pub fn word_count(text: &str) -> std::collections::HashMap<String, usize> {
    todo!("implement word_count")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn works() {
        let counts = word_count("Hello hello world!");
        assert_eq!(counts.get("hello"), Some(&2));
        assert_eq!(counts.get("world"), Some(&1));
        assert_eq!(counts.len(), 2);
    }
}
