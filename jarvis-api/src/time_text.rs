//! Times as text in API answers.

use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

/// RFC 3339 text, such as `2027-01-01T12:00:00Z`. Empty for a year the format
/// cannot hold; code that stores a time must handle that error itself.
pub(crate) fn ts(at: OffsetDateTime) -> String {
    at.format(&Rfc3339).unwrap_or_default()
}
