use std::error::Error;

use vergen_gitcl::{Emitter, GitclBuilder};

fn emit_git_info() -> Result<(), Box<dyn Error>> {
    Emitter::default()
        .add_instructions(
            &GitclBuilder::default()
                .describe(false, false, None)
                .build()?,
        )?
        .emit()?;

    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    emit_git_info()?;
    Ok(())
}
