use leptos::prelude::Resource;
use leptos::server::codee::{Decoder, Encoder, string::JsonSerdeCodec};
use serde::{Serialize, de::DeserializeOwned};
use std::future::Future;

pub(crate) type JsonResource<T> = Resource<T, ResourceJsonCodec>;

pub(crate) struct ResourceJsonCodec;

impl<T: Serialize> Encoder<T> for ResourceJsonCodec {
    type Error = serde_json::Error;
    type Encoded = String;

    fn encode(val: &T) -> Result<Self::Encoded, Self::Error> {
        JsonSerdeCodec::encode(val)
    }
}

impl<T: DeserializeOwned> Decoder<T> for ResourceJsonCodec {
    type Error = serde_json::Error;
    type Encoded = str;

    fn decode(val: &str) -> Result<T, Self::Error> {
        // Server functions already decode from byte slices. Reusing that path
        // avoids compiling a second set of JSON deserializers for hydration.
        serde_json::from_slice(val.as_bytes())
    }
}

#[track_caller]
pub(crate) fn json_resource<T, S, Fut>(
    source: impl Fn() -> S + Send + Sync + 'static,
    fetcher: impl Fn(S) -> Fut + Send + Sync + 'static,
) -> JsonResource<T>
where
    T: Serialize + DeserializeOwned + Send + Sync + 'static,
    S: PartialEq + Clone + Send + Sync + 'static,
    Fut: Future<Output = T> + Send + 'static,
{
    Resource::new_with_options(source, fetcher, false)
}

#[cfg(test)]
mod tests {
    use super::ResourceJsonCodec;
    use leptos::prelude::ServerFnError;
    use leptos::server::codee::{Decoder, Encoder, string::JsonSerdeCodec};

    type Payload = Result<String, ServerFnError>;

    #[test]
    fn resource_json_matches_leptos_codec() {
        for payload in [
            Ok("東京 \"Café\"\\\n".into()),
            Err(ServerFnError::ServerError("données indisponibles".into())),
        ] {
            let app_json = ResourceJsonCodec::encode(&payload).unwrap();
            let leptos_json = JsonSerdeCodec::encode(&payload).unwrap();
            assert_eq!(app_json, leptos_json);
            let leptos_decoded: Payload = JsonSerdeCodec::decode(&app_json).unwrap();
            let app_decoded: Payload = ResourceJsonCodec::decode(&leptos_json).unwrap();
            assert_eq!(leptos_decoded, payload);
            assert_eq!(app_decoded, payload);
        }
    }

    #[test]
    fn resource_json_rejects_malformed_input() {
        let malformed = r#"{"Ok":"unterminated}"#;
        assert!(<JsonSerdeCodec as Decoder<Payload>>::decode(malformed).is_err());
        assert!(<ResourceJsonCodec as Decoder<Payload>>::decode(malformed).is_err());
    }
}
