pub fn binary_search(values: &[i32], target: i32) -> Option<usize> {
    todo!("implement binary_search")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn works() {
        assert_eq!(binary_search(&[1, 3, 5, 7, 9], 7), Some(3));
        assert_eq!(binary_search(&[1, 3, 5], 4), None);
        assert_eq!(binary_search(&[], 1), None);
    }
}
