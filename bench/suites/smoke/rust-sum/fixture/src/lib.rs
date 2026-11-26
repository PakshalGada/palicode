pub fn sum(values: &[i64]) -> i64 {
    todo!("implement sum")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn works() {
        assert_eq!(sum(&[]), 0);
        assert_eq!(sum(&[1, 2, 3]), 6);
        assert_eq!(sum(&[-5, 5]), 0);
    }
}
