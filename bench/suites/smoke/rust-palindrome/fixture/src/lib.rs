pub fn is_palindrome(text: &str) -> bool {
    todo!("implement is_palindrome")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn works() {
        assert!(is_palindrome("racecar"));
        assert!(is_palindrome("A man, a plan, a canal: Panama"));
        assert!(!is_palindrome("hello"));
        assert!(is_palindrome(""));
    }
}
