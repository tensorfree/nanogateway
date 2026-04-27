//! Anthropic Messages parser.
//!
//! Implementation lands in PR 10 (request + non-streaming + streaming, all
//! three together because Anthropic's wire formats are uniform enough to be a
//! single PR). See design doc §6 and §16.
