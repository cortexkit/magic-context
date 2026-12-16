use cortexkit_agent_identity::ProjectPack;
use cortexkit_project_identity::Presence;
use sha2::{Digest, Sha256};

use super::ProjectContext;

/// Hash the decoded project snapshot, not its RPC envelope or transport
/// formatting. Document text is never read.
pub(super) fn digest(project: &ProjectContext) -> String {
    let mut snapshot = project.clone();
    // An unset record makes the same choice as an absent one. Keep the
    // established digest for both so a default pack does not change bytes.
    if !matches!(
        snapshot.project_pack,
        Presence::Present(ProjectPack::Set { .. })
    ) {
        snapshot.project_pack = Presence::Missing;
    }
    // Older replies sent null for a missing document. Preserve the digest
    // across the wire change without discarding historical document metadata.
    if matches!(snapshot.document, Presence::Missing) {
        snapshot.document = Presence::Present(None);
    }
    let canonical =
        serde_jcs::to_vec(&snapshot).expect("context contains only JCS-compatible fields");
    format!("{:x}", Sha256::digest(canonical))
}
