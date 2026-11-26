pub fn reverse(text: &str) -> String {
    todo!("implement reverse")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn works() {
        assert_eq!(reverse("abc"), "cba");
        assert_eq!(reverse("hello world"), "dlrow olleh");
        assert_eq!(reverse(""), "");
    }
}
