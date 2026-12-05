//! `Muz2.clap` wrapper hosting `muz-kernels` + `muz-rt` inside external DAWs,
//! coexisting cleanly beside legacy `Muz.clap`.
//!
//! [`Muz2ClapInstance`] is the safe host-agnostic device; `plugin` adapts it to
//! the CLAP C ABI exported through [`clap_entry`].

pub const MUZ2_CLAP_INSTRUMENT_ID: &str = "com.plausiblyreliable.muz2.instrument";
pub const MUZ2_CLAP_FX_ID: &str = "com.plausiblyreliable.muz2.fx";

mod instance;
mod midi;
mod plugin;
#[cfg(test)]
mod tests;

pub use instance::{
    HostTransport, MUZ2_BLOCK_FRAMES, MUZ2_TAIL_INFINITE, MUZ2_VOICES, Muz2ClapInstance, Muz2Error,
    Muz2Event, Muz2EventKind, Muz2Expression, Muz2PluginKind, NoteAddress,
};
pub use plugin::clap_entry;
