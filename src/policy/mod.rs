//! Pure view/session policy ported from the TypeScript frontend.
//!
//! Most of these were Vitest suites in the Tauri build (`privacyGate.test.ts`,
//! `powerPolicy.test.ts`, `trim.ts`). They have no UI or engine dependencies,
//! so they port one-for-one and stay unit-tested. The only thing that changed
//! is the language.

pub mod eco;
pub mod game;
pub mod privacy;
pub mod trim;
