use cortexkit_project_identity::Presence;
use sha2::{Digest, Sha256};

use super::ProjectContext;

/// Hash the decoded project snapshot, not its RPC envelope or transport
/// formatting. Document text is never read.
pub(super) fn digest(project: &ProjectContext) -> String {
    let mut snapshot = project.clone();
    // Leave out `project_pack` because the module does not use it yet. Include
    // it starting with the change that makes the project's pack record decide
    // a chat's pack.
    snapshot.project_pack = Presence::Missing;
    let canonical =
        serde_jcs::to_vec(&snapshot).expect("context contains only JCS-compatible fields");
    format!("{:x}", Sha256::digest(canonical))
}
