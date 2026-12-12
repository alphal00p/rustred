//! The p-library tests of rustred-app: one binary, one module per M2 task
//! (each module file names its owner).
mod assemble;
mod assemble4;
mod basis;
mod basis4;
mod batch_format;
mod batch_run;
mod channels;
mod channels_reference;
mod cli;
mod content;
mod custom;
mod diamond;
mod eps;
mod eps_bubbles;
mod iface4;
mod package;
mod perf;
mod portfolio;
mod presentation_keys;
mod sweep;
mod sweep_data;
mod sweep_route;
mod twosided;
mod validate4;

/// The app side of the frozen interfaces (plan M2 section 4), public path
/// `rustred_app::propagator`.
#[test]
fn the_frozen_signatures_hold() {
    use std::path::Path;
    use std::sync::Arc;

    use rustred::propagator::error::PError;
    use rustred::propagator::families::PFamiliesFile;
    use rustred::propagator::library::PLibrary;
    use rustred::propagator::presentation::Presentation;
    use rustred_app::propagator::{
        AssembleOptions, AssembledLibrary, CustomOwnerOptions, CustomOwnerPayload, CustomPayloads,
        PLibraryOptions, PLibrarySource, assemble_library, equivalent_p_libraries,
        generate_custom_owner, load_p_library, write_p_library,
    };

    let _: fn(
        &PFamiliesFile,
        u8,
        CustomPayloads,
        &AssembleOptions,
    ) -> Result<AssembledLibrary, PError> = assemble_library;
    let _: fn(&Presentation, &CustomOwnerOptions) -> Result<CustomOwnerPayload, PError> =
        generate_custom_owner;
    let _: fn(&AssembledLibrary, &Path) -> Result<(), PError> = write_p_library;
    let _: fn(PLibrarySource, &PLibraryOptions) -> Result<Arc<PLibrary>, PError> = load_p_library;
    let _: fn(&PLibrary, &PLibrary) -> Result<bool, PError> = equivalent_p_libraries;
}
