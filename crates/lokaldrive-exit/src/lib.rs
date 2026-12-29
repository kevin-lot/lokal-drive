//! Names for the early exits. Each `?` follows `or_error()` or `or_none()`: the reader of one line
//! knows what leaves the function, without the signature of the function that it calls.

/// Names an exit with an error.
pub trait OrError: Sized {
    /// Gives the `Result` unchanged: the `?` after it returns the error from the function.
    ///
    /// ```
    /// use std::num::ParseIntError;
    ///
    /// use lokaldrive_exit::OrError as _;
    ///
    /// fn double(text: &str) -> Result<u32, ParseIntError> {
    ///     let number: u32 = text.parse().or_error()?;
    ///     return Ok(number.saturating_mul(2));
    /// }
    ///
    /// assert_eq!(double("21"), Ok(42));
    /// assert!(double("no number").is_err());
    /// ```
    ///
    /// ```compile_fail,E0599
    /// use lokaldrive_exit::OrError as _;
    ///
    /// fn first(numbers: &[u32]) -> Option<u32> {
    ///     return Some(*numbers.first().or_error()?);
    /// }
    /// ```
    #[must_use = "it changes nothing: the `?` after it leaves the function"]
    fn or_error(self) -> Self;
}

/// Names an exit with `None`.
pub trait OrNone: Sized {
    /// Gives the `Option` unchanged: the `?` after it returns `None` from the function.
    ///
    /// ```
    /// use lokaldrive_exit::OrNone as _;
    ///
    /// fn double_first(numbers: &[u32]) -> Option<u32> {
    ///     let first = numbers.first().or_none()?;
    ///     return Some(first.saturating_mul(2));
    /// }
    ///
    /// assert_eq!(double_first(&[21, 1]), Some(42));
    /// assert_eq!(double_first(&[]), None);
    /// ```
    ///
    /// ```compile_fail,E0599
    /// use std::num::ParseIntError;
    ///
    /// use lokaldrive_exit::OrNone as _;
    ///
    /// fn number(text: &str) -> Result<u32, ParseIntError> {
    ///     return Ok(text.parse::<u32>().or_none()?);
    /// }
    /// ```
    #[must_use = "it changes nothing: the `?` after it leaves the function"]
    fn or_none(self) -> Self;
}

impl<T> OrNone for Option<T> {
    fn or_none(self) -> Self {
        return self;
    }
}

impl<T, E> OrError for Result<T, E> {
    fn or_error(self) -> Self {
        return self;
    }
}
