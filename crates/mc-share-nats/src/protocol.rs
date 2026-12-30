use async_nats::jetstream;
use cortexkit_bus_naming::federation::HUB_API_PREFIX;
use mc_share::hub::Unavailable;
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::connection::{Wire, REQUEST};

#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum Reply<T> {
    Error { error: jetstream::Error },
    Value(T),
}

impl<T> Reply<T> {
    pub(crate) fn value(self) -> Result<T, Unavailable> {
        match self {
            Self::Value(value) => Ok(value),
            Self::Error { .. } => Err(Unavailable::NoAnswer),
        }
    }
}

pub(crate) async fn api<T: DeserializeOwned>(
    wire: &Wire,
    endpoint: String,
    arguments: impl Serialize + Send,
) -> Result<Reply<T>, Unavailable> {
    let bytes = serde_json::to_vec(&arguments).map_err(|_| Unavailable::NoAnswer)?;
    decode_reply(
        wire.request(
            format!("{HUB_API_PREFIX}.{endpoint}"),
            &bytes,
            None,
            REQUEST,
        )
        .await?,
    )
}

pub(crate) fn decode_reply<T: DeserializeOwned>(
    message: async_nats::Message,
) -> Result<T, Unavailable> {
    if message.status.is_some() {
        return Err(Unavailable::NoAnswer);
    }
    serde_json::from_slice(&message.payload).map_err(|_| Unavailable::NoAnswer)
}
