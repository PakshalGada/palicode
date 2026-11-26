pub fn add(a: i32, b: i32) -> i32 {
    todo!("implement add")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn works() {
        assert_eq!(add(1, 2), 3);
        assert_eq!(add(-4, 4), 0);
        assert_eq!(add(10, -3), 7);
    }
}
