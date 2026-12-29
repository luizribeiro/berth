use roost_auth::TokenSpec;
use roost_types::TokenId;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{Resource, Validate, declare::collection};

pub type Token = Resource<TokenSpec, TokenStatus>;

collection! {
    Token(TokenSpec, PutKey),
    id: "token", path: "/v1/access/tokens", manifest: tokens as "tokens",
    target: Key, guests: Never,
    read: (KeyRead, Local),
    write: (KeyManage, Home, uses: [Outside(Handout)]),
    TOKEN_LIST: "List API tokens",
    TOKEN_GET: "Show an API token",
    TOKEN_PUT: "Create or replace an API token",
    TOKEN_DELETE: "Revoke an API token for good and free its name",
}

impl Validate for TokenSpec {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TokenStatus {
    pub id: TokenId,
    /// For good. The name can be given to another key.
    pub revoked: bool,
}
