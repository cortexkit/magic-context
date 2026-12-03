use super::*;

#[test]
fn a_cross_publication_fact_link_refuses_without_writing_either_store() {
    let fixture = Fixture::new();
    fixture.carry_rows();
    fixture
        .context()
        .execute_batch(
            "INSERT INTO memory_publications(publication_id,project_path,source_session_id)
        VALUES ('other-publication','other-project','other-chat');
        INSERT INTO memory_pending_facts(project_path,publication_id,fact_index,category,content)
        VALUES ('other-project','other-publication',1,'architecture','Evidence');
        INSERT INTO memory_fact_block_links(fact_id,block_id)
        SELECT last_insert_rowid(),id FROM memory_fact_blocks WHERE publication_id='publication';",
        )
        .unwrap();
    fixture.refuses_unchanged(&request(FORWARD), "fact_link_crosses_publications:");
}
