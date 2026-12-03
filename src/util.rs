use std::fmt::Display;

pub struct OrNA<'a, T>(pub &'a Option<T>);

impl<T: Display> Display for OrNA<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self.0 {
            Some(v) => v.fmt(f),
            None => f.write_str("N/A"),
        }
    }
}
