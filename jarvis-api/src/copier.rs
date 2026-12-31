//! Signal copier in Core: which channels are followed, with which
//! owner-approved config, and what became of each signal. Core holds no
//! exchange key and no limit; the copier broker does.

pub mod store;
