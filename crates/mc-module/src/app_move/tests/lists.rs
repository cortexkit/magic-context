use base64::Engine as _;
use sha2::{Digest, Sha256};

use super::*;

#[derive(Default)]
pub(super) struct SealedList(Mutex<Option<(String, Vec<u8>)>>);

impl SealedList {
    pub fn edit(&self, reply: &[u8], edit: impl FnOnce(&mut Value, &mut Value)) -> Vec<u8> {
        let mut reply: Value = serde_json::from_slice(reply).unwrap();
        let mut sealed = self.0.lock().unwrap();
        let (id, bytes) = sealed.as_mut().unwrap();
        let mut list: Value = serde_json::from_slice(bytes).unwrap();
        let result = &mut reply["result"];
        edit(result, &mut list);
        *bytes = serde_json::to_vec(&list).unwrap();
        let digest = format!("{:x}", Sha256::digest(&*bytes));
        *id = format!("own-list-{digest}");
        result["list"]["sha256"] = json!(digest);
        result["list"]["bytes"] = json!(bytes.len());
        result["list"]["id"] = json!(id);
        serde_json::to_vec(&reply).unwrap()
    }

    pub fn use_recorded(&self, reply: &[u8], list: &[u8]) {
        let reply: Value = serde_json::from_slice(reply).unwrap();
        *self.0.lock().unwrap() = Some((
            reply["result"]["list"]["id"].as_str().unwrap().into(),
            list.to_vec(),
        ));
    }

    pub fn answer(
        &self,
        method: &str,
        params: &Value,
        make: impl FnOnce(&str, &str) -> (String, Vec<Value>),
    ) -> Result<Vec<u8>, ClientError> {
        match method {
            personal::CHAT_LIST_DROP => {
                return Ok(serde_json::to_vec(
                    &json!({"result":{"dropped":params["sessions"],"kept":[]}}),
                )
                .unwrap())
            }
            crate::harness_switch::list::LIST_PAGE => {
                let sealed = self.0.lock().unwrap();
                let (id, bytes) = sealed.as_ref().unwrap();
                assert_eq!(params["list_id"], *id);
                let offset = params["offset"].as_u64().unwrap() as usize;
                let end = (offset + params["limit"].as_u64().unwrap() as usize).min(bytes.len());
                return Ok(serde_json::to_vec(&json!({"list_id":id,"offset":offset,
                    "next_offset":(end < bytes.len()).then_some(end),
                    "data_base64":base64::engine::general_purpose::STANDARD.encode(&bytes[offset..end])})).unwrap());
            }
            personal::CHAT_LIST => (),
            _ => panic!("unexpected call {method}"),
        }
        let session = params["source"]["session"].as_str().unwrap();
        let harness = params["source"]["harness"].as_str().unwrap();
        let floor = params["tag_floor"].as_u64().unwrap();
        let (folder, mut rows) = make(harness, session);
        let version = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&(&rows, floor)).unwrap())
        );
        let from = params["parts_from"].as_str();
        let boundary = from
            .map(|mid| {
                rows.iter()
                    .position(|row| row["mid"] == mid)
                    .ok_or_else(|| {
                        ClientError::refused("not_on_path", "The summary end is not in this chat.")
                    })
            })
            .transpose()?;
        if params["known_version"] == version {
            return Ok(serde_json::to_vec(
                &json!({"result":{"unchanged":true,"source_version":version}}),
            )
            .unwrap());
        }
        let last = rows
            .iter()
            .rev()
            .find(|row| row["entry"].is_u64())
            .map(|row| json!({"entry":row["entry"],"mid":row["mid"]}));
        let numbers_before = boundary.map(|i| highest(&rows[..i], floor));
        let tag_highest = highest(&rows, floor);
        if let Some(prefix) = boundary {
            for row in &mut rows[..prefix] {
                for member in ["numbers", "parts", "source_parts", "source_mid"] {
                    row.as_object_mut().unwrap().remove(member);
                }
            }
        }
        let messages = rows.len();
        let bytes = serde_json::to_vec(&json!({"messages":rows,"newest":last,"tag_floor":floor,"parts_from":from,"numbers_before":numbers_before})).unwrap();
        let digest = format!("{:x}", Sha256::digest(&bytes));
        let id = format!("own-list-{digest}");
        let reply = json!({"result":{"harness":harness,"session":format!("own-{harness}-{session}"),
            "session_ref":format!("mock-{harness}-{session}"),"folder":folder,"tag_floor":floor,"tag_highest":tag_highest,
            "source_version":version,"list":{"id":id,"sha256":digest,"bytes":bytes.len(),"messages":messages}}});
        *self.0.lock().unwrap() = Some((id, bytes));
        Ok(serde_json::to_vec(&reply).unwrap())
    }
}

fn highest(rows: &[Value], floor: u64) -> u64 {
    rows.iter()
        .filter_map(|row| row["numbers"].as_array())
        .flatten()
        .filter_map(|row| row["number"].as_u64())
        .max()
        .unwrap_or(floor)
}
