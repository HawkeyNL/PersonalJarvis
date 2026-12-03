//! Read-only Solana JSON-RPC reads against two independent providers.
//!
//! Only `getAccountInfo`, `getTokenLargestAccounts`, for
//! [`crate::discovery`] and wallet polling `getSignaturesForAddress` and
//! `getTransaction`, and for [`crate::balances`] `getBalance` and
//! `getTokenAccountsByOwner`, are called, at `confirmed` commitment.
//! [`CrossCheckedRpc`] asks both providers and fails with
//! [`MarketDataError::ProviderDisagreement`] unless they agree exactly;
//! only values built from its reads (here and in [`crate::pools::read`]) are
//! wrapped in the [`CrossChecked`] type the snapshot mapping takes.
//! Discovery and wallet polling
//! ([`CrossCheckedRpc::signatures_for_address`],
//! [`CrossCheckedRpc::transaction`]) read the primary provider alone and
//! never produce a [`CrossChecked`] value.
// ponytail: response slots are not compared, so two providers that lag the
// same way agree on stale state; pass `minContextSlot` if that shows up.

use std::fmt;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use reqwest::Url;
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use zeroize::Zeroizing;

use crate::http::{checked_url, Http, DEFAULT_BACKOFF};
use crate::token2022::{parse_mint, MintAccount, TokenProgram};
use crate::{u64_string, validate_address, validate_signature, MarketDataError, Provider};

/// Spacing per provider: 4 requests/s, under the public mainnet per-method
/// limit (40 per 10 s).
const GAP: Duration = Duration::from_millis(250);

/// An RPC provider URL. Providers often put the API key in the path or query,
/// so the whole URL is treated as a secret: zeroized on drop, never shown by
/// `Debug`, and never put into an error.
pub struct RpcEndpoint {
    url: Zeroizing<String>,
    host: String,
}

impl RpcEndpoint {
    /// Accept a credential-free (no user/password) https URL on an
    /// allowlisted host.
    pub fn new(url: String) -> Result<Self, MarketDataError> {
        let url = Zeroizing::new(url);
        let host = checked_url(&url)?
            .host_str()
            .ok_or(MarketDataError::InvalidUrl)?
            .to_owned();
        Ok(Self { url, host })
    }

    /// The URL for one request. reqwest keeps its own (not zeroized) copy.
    pub(crate) fn url(&self) -> Result<Url, MarketDataError> {
        Url::parse(&self.url).map_err(|_| MarketDataError::InvalidUrl)
    }

    /// A plain-HTTP endpoint for the local test server.
    #[cfg(test)]
    pub(crate) fn local(base: &str) -> Self {
        Self {
            url: Zeroizing::new(base.to_owned()),
            host: "localhost".to_owned(),
        }
    }
}

impl fmt::Debug for RpcEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RpcEndpoint")
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

/// JSON-RPC error codes inside an HTTP 200 that block the provider like a
/// 429: `-32005` is "node unhealthy / behind" (not a rate limit, but backing
/// off from a lagging node also fails closed), `-32429` is a rate limit.
pub(crate) const BACKOFF_CODES: &[i64] = &[-32005, -32429];

/// One RPC provider. Crate-private: callers read through [`CrossCheckedRpc`].
pub(crate) struct RpcClient {
    http: Http,
    endpoint: RpcEndpoint,
}

impl fmt::Debug for RpcClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RpcClient")
            .field("provider", &self.http.provider())
            .field("endpoint", &self.endpoint)
            .finish()
    }
}

#[derive(Deserialize)]
struct Reply<T> {
    jsonrpc: String,
    id: Value,
    /// `None` only when the field is absent, so a method whose result may be
    /// `null` (`getTransaction`) can ask for an `Option`.
    #[serde(
        default = "Option::default",
        deserialize_with = "present",
        bound(deserialize = "T: Deserialize<'de>")
    )]
    result: Option<T>,
    error: Option<ReplyError>,
}

fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Deserialize)]
pub(crate) struct ReplyError {
    pub code: i64,
}

#[derive(Deserialize)]
struct WithContext<T> {
    value: T,
}

#[derive(Deserialize)]
struct AccountValue {
    /// `[data, encoding]`.
    data: (String, String),
    owner: String,
}

/// An account's owner program and raw data, as read with `getAccountInfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawAccount {
    pub owner: String,
    pub data: Vec<u8>,
}

/// One token account from `getTokenLargestAccounts`, amount in raw units.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TokenAccountBalance {
    pub address: String,
    #[serde(deserialize_with = "u64_string")]
    pub amount: u64,
}

#[derive(Deserialize)]
struct KeyedTokenAccount {
    account: ParsedTokenAccount,
}

#[derive(Deserialize)]
struct ParsedTokenAccount {
    data: TokenData,
}

/// `jsonParsed` falls back to raw data for an account the provider cannot
/// parse.
#[derive(Deserialize)]
#[serde(untagged)]
enum TokenData {
    Parsed(ParsedTokenData),
    Raw(serde::de::IgnoredAny),
}

#[derive(Deserialize)]
struct ParsedTokenData {
    parsed: ParsedTokenInfo,
}

#[derive(Deserialize)]
struct ParsedTokenInfo {
    info: TokenAccountInfo,
}

/// One token account of `getTokenAccountsByOwner` (`jsonParsed`).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TokenAccountInfo {
    pub mint: String,
    pub owner: String,
    pub token_amount: TokenAmount,
}

#[derive(Debug, Deserialize)]
pub(crate) struct TokenAmount {
    #[serde(deserialize_with = "u64_string")]
    pub amount: u64,
    pub decimals: u8,
}

/// Most signatures one `getSignaturesForAddress` call may ask for (RPC spec).
pub const MAX_SIGNATURES_PER_CALL: usize = 1000;

/// Most account keys (static plus loaded) a transaction can reference: its
/// instructions index them with one byte.
const MAX_ACCOUNT_KEYS: usize = 256;

/// One entry of `getSignaturesForAddress`, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignatureInfo {
    pub signature: String,
    pub block_time: Option<i64>,
    /// `Some` when the transaction failed.
    pub err: Option<Value>,
}

/// The parts of a `getTransaction` reply (`json` encoding) that discovery
/// and [`crate::swaps`] read. Legacy, v0 and v1 transactions share this
/// shape.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Transaction {
    pub(crate) slot: u64,
    pub(crate) block_time: Option<i64>,
    pub(crate) meta: Option<TransactionMeta>,
    pub(crate) transaction: TransactionBody,
}

impl Transaction {
    /// The fee payer (account key 0): in a pool's transaction, normally the
    /// trader.
    pub fn fee_payer(&self) -> Option<&str> {
        self.transaction
            .message
            .account_keys
            .first()
            .map(String::as_str)
    }

    /// The message keys followed by a v0 transaction's loaded writable and
    /// then readonly keys: the order every account index refers to.
    pub(crate) fn account_keys(&self) -> Vec<&str> {
        self.transaction
            .message
            .account_keys
            .iter()
            .chain(
                self.meta
                    .iter()
                    .flat_map(|meta| &meta.loaded_addresses)
                    .flat_map(|l| l.writable.iter().chain(&l.readonly)),
            )
            .map(String::as_str)
            .collect()
    }

    /// No list larger than a transaction can hold. The body cap already
    /// bounds memory; this refuses replies no real transaction produces.
    fn within_bounds(&self) -> bool {
        let fits = |len: usize| len <= MAX_ACCOUNT_KEYS;
        fits(self.account_keys().len())
            && fits(self.transaction.signatures.len())
            && self.meta.as_ref().is_none_or(|meta| {
                fits(meta.pre_balances.len())
                    && fits(meta.post_balances.len())
                    && [&meta.pre_token_balances, &meta.post_token_balances]
                        .into_iter()
                        .all(|list| list.as_ref().is_none_or(|list| fits(list.len())))
            })
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct TransactionBody {
    /// The first one is the transaction's id.
    #[serde(default)]
    pub signatures: Vec<String>,
    pub message: Message,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Message {
    pub account_keys: Vec<String>,
    pub instructions: Vec<Instruction>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Instruction {
    pub program_id_index: usize,
    pub accounts: Vec<usize>,
    /// Base58.
    pub data: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TransactionMeta {
    pub err: Option<Value>,
    /// Lamports the fee payer (account key 0) paid, priority fee included.
    pub fee: u64,
    /// Lamports of every account key, before and after.
    pub pre_balances: Vec<u64>,
    pub post_balances: Vec<u64>,
    /// Token accounts that existed before / after; `None` when the node did
    /// not record them.
    pub pre_token_balances: Option<Vec<TokenBalance>>,
    pub post_token_balances: Option<Vec<TokenBalance>>,
    pub inner_instructions: Option<Vec<InnerInstructions>>,
    /// Address-lookup-table keys of a v0 transaction, appended to the
    /// message keys in this order.
    pub loaded_addresses: Option<LoadedAddresses>,
}

/// One token account in `pre`/`postTokenBalances`. Only the raw amount and
/// decimals are read, never the float `uiAmount`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TokenBalance {
    pub account_index: usize,
    pub mint: String,
    /// Absent in very old transactions.
    pub owner: Option<String>,
    pub ui_token_amount: TokenAmount,
}

#[derive(Debug, Deserialize)]
pub(crate) struct InnerInstructions {
    /// The top-level instruction these were invoked from.
    pub index: usize,
    pub instructions: Vec<Instruction>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct LoadedAddresses {
    pub writable: Vec<String>,
    pub readonly: Vec<String>,
}

impl RpcClient {
    /// `index` names the provider in errors (`0` primary, `1` secondary).
    pub fn new(index: u8, endpoint: RpcEndpoint) -> Result<Self, MarketDataError> {
        Ok(Self {
            http: Http::new(Provider::SolanaRpc(index), GAP)?,
            endpoint,
        })
    }

    #[cfg(test)]
    pub(crate) fn plain(index: u8, base: &str) -> Self {
        Self {
            http: Http::plain(Provider::SolanaRpc(index), Duration::ZERO),
            endpoint: RpcEndpoint::local(base),
        }
    }

    fn invalid(&self, reason: &'static str) -> MarketDataError {
        MarketDataError::InvalidData {
            provider: self.http.provider(),
            reason,
        }
    }

    pub(crate) async fn call<T: DeserializeOwned>(
        &self,
        method: &'static str,
        params: Value,
    ) -> Result<T, MarketDataError> {
        let url = self.endpoint.url()?;
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let reply: Reply<T> = self.http.json(self.http.post(url).json(&body)).await?;
        if reply.jsonrpc != "2.0" || reply.id != json!(1) {
            return Err(self.invalid("not a JSON-RPC 2.0 reply to this request"));
        }
        match (reply.result, reply.error) {
            (_, Some(error)) if BACKOFF_CODES.contains(&error.code) => {
                Err(self.http.rate_limited(DEFAULT_BACKOFF))
            }
            (_, Some(error)) => Err(MarketDataError::Rpc {
                provider: self.http.provider(),
                code: error.code,
            }),
            (Some(result), None) => Ok(result),
            (None, None) => Err(self.invalid("reply has neither result nor error")),
        }
    }

    /// The SOL balance of `address`, in lamports.
    pub(crate) async fn balance(&self, address: &str) -> Result<u64, MarketDataError> {
        validate_address(address)?;
        let reply: WithContext<u64> = self
            .call(
                "getBalance",
                json!([address, { "commitment": "confirmed" }]),
            )
            .await?;
        Ok(reply.value)
    }

    /// Every token account `owner` holds under one token program
    /// (`jsonParsed`), `None` for one the provider could not parse. Only the
    /// mint, owner and raw amount with its decimals are read; token names
    /// and symbols are never deserialized.
    pub(crate) async fn token_accounts_by_owner(
        &self,
        owner: &str,
        program: &'static str,
    ) -> Result<Vec<Option<TokenAccountInfo>>, MarketDataError> {
        validate_address(owner)?;
        let reply: WithContext<Vec<KeyedTokenAccount>> = self
            .call(
                "getTokenAccountsByOwner",
                json!([
                    owner,
                    { "programId": program },
                    { "encoding": "jsonParsed", "commitment": "confirmed" }
                ]),
            )
            .await?;
        Ok(reply
            .value
            .into_iter()
            .map(|keyed| match keyed.account.data {
                TokenData::Parsed(data) => Some(data.parsed.info),
                TokenData::Raw(_) => None,
            })
            .collect())
    }

    /// What `owner` holds of `mint` over all its token accounts, in raw
    /// units. An account the provider could not parse, or one of another
    /// owner or mint, fails the read.
    pub(crate) async fn owner_balance(
        &self,
        owner: &str,
        mint: &str,
    ) -> Result<u64, MarketDataError> {
        validate_address(owner)?;
        validate_address(mint)?;
        let reply: WithContext<Vec<KeyedTokenAccount>> = self
            .call(
                "getTokenAccountsByOwner",
                json!([
                    owner,
                    { "mint": mint },
                    { "encoding": "jsonParsed", "commitment": "confirmed" }
                ]),
            )
            .await?;
        reply
            .value
            .into_iter()
            .try_fold(0u64, |sum, keyed| match keyed.account.data {
                TokenData::Parsed(data)
                    if data.parsed.info.mint == mint && data.parsed.info.owner == owner =>
                {
                    sum.checked_add(data.parsed.info.token_amount.amount)
                        .ok_or_else(|| self.invalid("token balances overflow"))
                }
                _ => Err(self.invalid("token account is not the owner's account of the mint")),
            })
    }

    /// Read any account; `what` names it in the not-found error.
    pub async fn account(
        &self,
        address: &str,
        what: &'static str,
    ) -> Result<RawAccount, MarketDataError> {
        validate_address(address)?;
        let reply: WithContext<Option<AccountValue>> = self
            .call(
                "getAccountInfo",
                json!([address, { "encoding": "base64", "commitment": "confirmed" }]),
            )
            .await?;
        let account = reply.value.ok_or(MarketDataError::NotFound(what))?;
        let (data, encoding) = account.data;
        if encoding != "base64" {
            return Err(self.invalid("account data is not base64"));
        }
        let data = STANDARD
            .decode(data)
            .map_err(|_| self.invalid("account data is not valid base64"))?;
        Ok(RawAccount {
            owner: account.owner,
            data,
        })
    }

    /// Read and parse a mint account (SPL Token or Token-2022).
    pub async fn mint(&self, mint: &str) -> Result<MintAccount, MarketDataError> {
        let account = self.account(mint, "mint account").await?;
        let program = TokenProgram::from_owner(&account.owner)
            .ok_or_else(|| self.invalid("account is not owned by a token program"))?;
        parse_mint(program, &account.data).map_err(|e| self.invalid(e.0))
    }

    /// The largest token accounts of `mint` (at most 20, per the RPC spec).
    pub async fn largest_accounts(
        &self,
        mint: &str,
    ) -> Result<Vec<TokenAccountBalance>, MarketDataError> {
        validate_address(mint)?;
        let reply: WithContext<Vec<TokenAccountBalance>> = self
            .call(
                "getTokenLargestAccounts",
                json!([mint, { "commitment": "confirmed" }]),
            )
            .await?;
        Ok(reply.value)
    }

    /// Up to `limit` signatures of transactions that touched `address`,
    /// newest first, starting after `before` and stopping before `until`
    /// (both exclusive) when given. Every returned signature is valid, so
    /// callers may use any of them as the next cursor.
    pub(crate) async fn signatures_for_address(
        &self,
        address: &str,
        before: Option<&str>,
        until: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SignatureInfo>, MarketDataError> {
        validate_address(address)?;
        if !(1..=MAX_SIGNATURES_PER_CALL).contains(&limit) {
            return Err(MarketDataError::InvalidInput("signature limit"));
        }
        let mut config = json!({ "limit": limit, "commitment": "confirmed" });
        for (name, cursor) in [("before", before), ("until", until)] {
            if let Some(cursor) = cursor {
                validate_signature(cursor)?;
                config[name] = json!(cursor);
            }
        }
        let list: Vec<SignatureInfo> = self
            .call("getSignaturesForAddress", json!([address, config]))
            .await?;
        if list.len() > limit {
            return Err(self.invalid("more signatures than requested"));
        }
        if list
            .iter()
            .any(|s| validate_signature(&s.signature).is_err())
        {
            return Err(self.invalid("signature list holds an invalid signature"));
        }
        Ok(list)
    }

    /// One transaction, `None` when the provider does not have it. A reply
    /// whose first signature is not `signature` is refused, so callers may
    /// trust that it is the transaction they asked for.
    /// Versions up to 1 are accepted (pump.fun already sends v1).
    pub(crate) async fn transaction(
        &self,
        signature: &str,
    ) -> Result<Option<Transaction>, MarketDataError> {
        validate_signature(signature)?;
        let tx: Option<Transaction> = self
            .call(
                "getTransaction",
                json!([signature, {
                    "encoding": "json",
                    "commitment": "confirmed",
                    "maxSupportedTransactionVersion": 1
                }]),
            )
            .await?;
        if let Some(tx) = &tx {
            if !tx.within_bounds() {
                return Err(self.invalid("transaction lists more accounts than it can hold"));
            }
            if tx.transaction.signatures.first().map(String::as_str) != Some(signature) {
                return Err(self.invalid("transaction is not the one asked for"));
            }
        }
        Ok(tx)
    }
}

/// Two independent RPC providers that must agree on every read.
#[derive(Debug)]
pub struct CrossCheckedRpc {
    primary: RpcClient,
    secondary: RpcClient,
}

impl CrossCheckedRpc {
    /// Refuses two endpoints on the same host: that is one provider, not two.
    pub fn new(primary: RpcEndpoint, secondary: RpcEndpoint) -> Result<Self, MarketDataError> {
        if primary.host == secondary.host {
            return Err(MarketDataError::InvalidInput(
                "RPC providers must be independent",
            ));
        }
        Ok(Self {
            primary: RpcClient::new(0, primary)?,
            secondary: RpcClient::new(1, secondary)?,
        })
    }

    #[cfg(test)]
    pub(crate) fn from_clients(primary: RpcClient, secondary: RpcClient) -> Self {
        Self { primary, secondary }
    }

    /// The primary provider alone, for reads that need no agreement.
    pub(crate) fn primary(&self) -> &RpcClient {
        &self.primary
    }

    /// Up to `limit` (1 to [`MAX_SIGNATURES_PER_CALL`]) signatures of
    /// transactions that touched `address`, newest first, between `before`
    /// and `until` (both exclusive) when given.
    ///
    /// Reads the primary provider alone, like discovery: for polling a
    /// wallet, never for a filter decision.
    pub async fn signatures_for_address(
        &self,
        address: &str,
        before: Option<&str>,
        until: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SignatureInfo>, MarketDataError> {
        self.primary
            .signatures_for_address(address, before, until, limit)
            .await
    }

    /// One transaction from the primary provider alone, `None` when it does
    /// not have it. See [`crate::swaps::parse_swap`].
    pub async fn transaction(
        &self,
        signature: &str,
    ) -> Result<Option<Transaction>, MarketDataError> {
        self.primary.transaction(signature).await
    }

    pub async fn mint(&self, mint: &str) -> Result<CrossChecked<MintAccount>, MarketDataError> {
        let (a, b) = tokio::join!(self.primary.mint(mint), self.secondary.mint(mint));
        agree(mint, a?, b?, "mint account")
    }

    /// Any account, read identically by both providers.
    pub(crate) async fn account(
        &self,
        address: &str,
        what: &'static str,
    ) -> Result<RawAccount, MarketDataError> {
        let (a, b) = tokio::join!(
            self.primary.account(address, what),
            self.secondary.account(address, what)
        );
        agree(address, a?, b?, what).map(|agreed| agreed.value)
    }

    /// Both lists sorted by amount (largest first) then address, so ties in
    /// a different order are not a disagreement.
    // ponytail: exact match; balances that move between the two reads fail
    // the check, add a tolerance only if live churn makes it flap.
    pub async fn largest_accounts(
        &self,
        mint: &str,
    ) -> Result<CrossChecked<Vec<TokenAccountBalance>>, MarketDataError> {
        let (a, b) = tokio::join!(
            self.primary.largest_accounts(mint),
            self.secondary.largest_accounts(mint)
        );
        let sort = |mut v: Vec<TokenAccountBalance>| {
            v.sort_by(|x, y| {
                y.amount
                    .cmp(&x.amount)
                    .then_with(|| x.address.cmp(&y.address))
            });
            v
        };
        agree(mint, sort(a?), sort(b?), "largest token accounts")
    }

    /// What `owner` holds of `mint`, in raw units, read identically by both
    /// providers. Used for a creator's balance in the rug checks.
    pub async fn owner_balance(
        &self,
        owner: &str,
        mint: &str,
    ) -> Result<CrossChecked<u64>, MarketDataError> {
        let (a, b) = tokio::join!(
            self.primary.owner_balance(owner, mint),
            self.secondary.owner_balance(owner, mint)
        );
        agree(mint, a?, b?, "owner balance")
    }

    /// Any account, `None` when it does not exist; both providers must give
    /// the same answer, absence included.
    pub(crate) async fn optional_account(
        &self,
        address: &str,
        what: &'static str,
    ) -> Result<Option<RawAccount>, MarketDataError> {
        let read = |result: Result<RawAccount, MarketDataError>| match result {
            Ok(account) => Ok(Some(account)),
            Err(MarketDataError::NotFound(_)) => Ok(None),
            Err(error) => Err(error),
        };
        let (a, b) = tokio::join!(
            self.primary.account(address, what),
            self.secondary.account(address, what)
        );
        agree(address, read(a)?, read(b)?, what).map(|agreed| agreed.value)
    }
}

/// A value two independent RPC providers returned identically for `mint`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrossChecked<T> {
    pub(crate) mint: String,
    pub(crate) value: T,
}

impl<T> CrossChecked<T> {
    /// The mint address this value was read for.
    pub fn mint(&self) -> &str {
        &self.mint
    }

    pub fn get(&self) -> &T {
        &self.value
    }
}

/// The value both providers returned, or an error naming what differs.
fn agree<T: PartialEq>(
    mint: &str,
    a: T,
    b: T,
    what: &'static str,
) -> Result<CrossChecked<T>, MarketDataError> {
    if a == b {
        Ok(CrossChecked {
            mint: mint.to_owned(),
            value: a,
        })
    } else {
        Err(MarketDataError::ProviderDisagreement(what))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{ok_json, serve};
    use crate::token2022::tests::{base_mint, mint_2022};
    use jarvis_onchain::types::ExtensionKind;

    fn account_info(owner: &str, data: &[u8]) -> String {
        include_str!("../fixtures/rpc_get_account_info.json")
            .replace("{OWNER}", owner)
            .replace("{DATA}", &STANDARD.encode(data))
    }

    async fn client(
        index: u8,
        body: &str,
    ) -> (RpcClient, std::sync::Arc<std::sync::Mutex<Vec<u8>>>) {
        let (base, seen) = serve(ok_json(body)).await;
        (RpcClient::plain(index, &base), seen)
    }

    #[tokio::test]
    async fn reads_a_token_2022_mint() {
        let data = mint_2022(&[(18, vec![0; 64])]);
        let (rpc, seen) = client(
            0,
            &account_info(crate::token2022::TOKEN_2022_PROGRAM, &data),
        )
        .await;
        let mint = rpc
            .mint("So11111111111111111111111111111111111111112")
            .await
            .unwrap();
        assert_eq!(mint.program, TokenProgram::Token2022);
        assert_eq!(mint.extensions[0].kind, ExtensionKind::MetadataPointer);
        let request = String::from_utf8(seen.lock().unwrap().clone()).unwrap();
        assert!(request.starts_with("POST "));
        assert!(request.contains(r#""method":"getAccountInfo""#));
        assert!(request.contains(r#""encoding":"base64""#));
    }

    #[tokio::test]
    async fn refuses_non_token_owner_null_account_and_rpc_errors() {
        let mint = "So11111111111111111111111111111111111111112";
        let (rpc, _) = client(
            0,
            &account_info("11111111111111111111111111111111", &base_mint(None, None)),
        )
        .await;
        assert!(matches!(
            rpc.mint(mint).await,
            Err(MarketDataError::InvalidData { .. })
        ));

        let (rpc, _) = client(
            0,
            r#"{"jsonrpc":"2.0","id":1,"result":{"context":{"slot":1},"value":null}}"#,
        )
        .await;
        assert!(matches!(
            rpc.mint(mint).await,
            Err(MarketDataError::NotFound(_))
        ));

        let (rpc, _) = client(
            0,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"Invalid param"}}"#,
        )
        .await;
        assert!(matches!(
            rpc.mint(mint).await,
            Err(MarketDataError::Rpc { code: -32602, .. })
        ));

        let (rpc, _) = client(
            0,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32429,"message":"rate limited"}}"#,
        )
        .await;
        for _ in 0..2 {
            assert!(matches!(
                rpc.mint(mint).await,
                Err(MarketDataError::RateLimited { .. })
            ));
        }

        let (rpc, _) = client(
            0,
            r#"{"jsonrpc":"2.0","id":7,"result":{"context":{"slot":1},"value":null}}"#,
        )
        .await;
        assert!(matches!(
            rpc.mint(mint).await,
            Err(MarketDataError::InvalidData { .. })
        ));

        let (rpc, _) = client(
            0,
            &account_info(crate::token2022::SPL_TOKEN_PROGRAM, &[1, 2, 3]),
        )
        .await;
        assert!(matches!(
            rpc.mint(mint).await,
            Err(MarketDataError::InvalidData { .. })
        ));

        assert!(matches!(
            rpc.mint("../etc").await,
            Err(MarketDataError::InvalidInput(_))
        ));
    }

    #[tokio::test]
    async fn reads_largest_accounts() {
        let (rpc, _) = client(
            0,
            include_str!("../fixtures/rpc_get_token_largest_accounts.json"),
        )
        .await;
        let accounts = rpc
            .largest_accounts("So11111111111111111111111111111111111111112")
            .await
            .unwrap();
        assert_eq!(accounts.len(), 3);
        assert_eq!(accounts[0].amount, 400_000_000_000_000);

        let bad = r#"{"jsonrpc":"2.0","id":1,"result":{"context":{"slot":1},"value":[{"address":"x","amount":"-5"}]}}"#;
        let (rpc, _) = client(0, bad).await;
        assert!(matches!(
            rpc.largest_accounts("So11111111111111111111111111111111111111112")
                .await,
            Err(MarketDataError::Decode { .. })
        ));
    }

    #[tokio::test]
    async fn cross_check_fails_on_disagreement() {
        let mint = "So11111111111111111111111111111111111111112";
        let spl = crate::token2022::SPL_TOKEN_PROGRAM;
        let revoked = account_info(spl, &base_mint(None, None));
        let active = account_info(spl, &base_mint(Some(1), None));

        let (a, _) = client(0, &revoked).await;
        let (b, _) = client(1, &revoked).await;
        let agreed = CrossCheckedRpc::from_clients(a, b)
            .mint(mint)
            .await
            .unwrap();
        assert_eq!(agreed.get().mint_authority, None);
        assert_eq!(agreed.mint(), mint);

        let (a, _) = client(0, &revoked).await;
        let (b, _) = client(1, &active).await;
        assert!(matches!(
            CrossCheckedRpc::from_clients(a, b).mint(mint).await,
            Err(MarketDataError::ProviderDisagreement("mint account"))
        ));

        // One provider failing fails the read.
        let (a, _) = client(0, &revoked).await;
        let (b, _) = client(1, "{}").await;
        assert!(CrossCheckedRpc::from_clients(a, b)
            .mint(mint)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn cross_check_ignores_tie_order_only() {
        let mint = "So11111111111111111111111111111111111111112";
        let list = |entries: &str| {
            format!(
                r#"{{"jsonrpc":"2.0","id":1,"result":{{"context":{{"slot":1}},"value":[{entries}]}}}}"#
            )
        };
        let ab = list(r#"{"address":"A","amount":"5"},{"address":"B","amount":"5"}"#);
        let ba = list(r#"{"address":"B","amount":"5"},{"address":"A","amount":"5"}"#);
        let moved = list(r#"{"address":"A","amount":"6"},{"address":"B","amount":"5"}"#);
        let (a, _) = client(0, &ab).await;
        let (b, _) = client(1, &ba).await;
        assert!(CrossCheckedRpc::from_clients(a, b)
            .largest_accounts(mint)
            .await
            .is_ok());
        let (a, _) = client(0, &ab).await;
        let (b, _) = client(1, &moved).await;
        assert!(matches!(
            CrossCheckedRpc::from_clients(a, b)
                .largest_accounts(mint)
                .await,
            Err(MarketDataError::ProviderDisagreement(_))
        ));
    }

    #[tokio::test]
    async fn wallet_polling_reads_the_primary_with_cursors() {
        let address = "So11111111111111111111111111111111111111112";
        let sig = |c: char| c.to_string().repeat(88);
        let page = format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":[{{"signature":"{}","blockTime":1,"err":null}}]}}"#,
            sig('b')
        );
        let (a, seen) = client(0, &page).await;
        // The secondary would fail every read: it is never asked.
        let (b, _) = client(1, "{}").await;
        let rpc = CrossCheckedRpc::from_clients(a, b);
        let list = rpc
            .signatures_for_address(address, Some(&sig('c')), Some(&sig('a')), 1000)
            .await
            .unwrap();
        assert_eq!(list[0].signature, sig('b'));
        let request = String::from_utf8(seen.lock().unwrap().clone()).unwrap();
        assert!(request.contains(&format!(r#""before":"{}""#, sig('c'))));
        assert!(request.contains(&format!(r#""until":"{}""#, sig('a'))));
        assert!(request.contains(r#""limit":1000"#));

        for (before, limit) in [
            (None, 0),
            (None, MAX_SIGNATURES_PER_CALL + 1),
            (Some("x/y"), 1),
        ] {
            assert!(matches!(
                rpc.signatures_for_address(address, before, None, limit)
                    .await,
                Err(MarketDataError::InvalidInput(_))
            ));
        }
        // A returned signature that could not serve as a cursor fails the page.
        let bad = r#"{"jsonrpc":"2.0","id":1,"result":[{"signature":"not/valid","blockTime":1,"err":null}]}"#;
        let (a, _) = client(0, bad).await;
        let (b, _) = client(1, "{}").await;
        assert!(matches!(
            CrossCheckedRpc::from_clients(a, b)
                .signatures_for_address(address, None, None, 5)
                .await,
            Err(MarketDataError::InvalidData { .. })
        ));
    }

    #[tokio::test]
    async fn transactions_with_impossible_sizes_are_refused() {
        let reply = include_str!("../fixtures/swaps/pump_curve_buy.json");
        let signature = "4rnsnsk6HDumbtjkuG6EXJ21gEsyyjTXUNkhm8Q4UBWMW1iQLKWQYYZuipf8eeZUaaaBi67529G1k83y3ycc6vau";
        let (a, _) = client(0, reply).await;
        let (b, _) = client(1, "{}").await;
        let tx = CrossCheckedRpc::from_clients(a, b)
            .transaction(signature)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(tx.slot, 384_841_558);

        // The provider answers with another transaction.
        let (rpc, _) = client(0, reply).await;
        assert!(matches!(
            rpc.transaction(&"5".repeat(88)).await,
            Err(MarketDataError::InvalidData { .. })
        ));

        let mut big: Value = serde_json::from_str(reply).unwrap();
        let keys = big["result"]["transaction"]["message"]["accountKeys"].clone();
        big["result"]["meta"]["loadedAddresses"] =
            json!({ "writable": vec![keys[0].clone(); MAX_ACCOUNT_KEYS], "readonly": [] });
        let (rpc, _) = client(0, &big.to_string()).await;
        assert!(matches!(
            rpc.transaction(signature).await,
            Err(MarketDataError::InvalidData { .. })
        ));
    }

    #[test]
    fn endpoints_are_allowlisted_redacted_and_independent() {
        let key = "https://mainnet.helius-rpc.com/?api-key=secret-123";
        let endpoint = RpcEndpoint::new(key.to_owned()).unwrap();
        let shown = format!("{endpoint:?}");
        assert!(!shown.contains("secret-123"), "{shown}");
        assert!(shown.contains("mainnet.helius-rpc.com"));
        let client = RpcClient::new(0, endpoint).unwrap();
        assert!(!format!("{client:?}").contains("secret-123"));

        assert!(matches!(
            RpcEndpoint::new("https://rpc.evil.example/?api-key=x".to_owned()),
            Err(MarketDataError::HostNotAllowed)
        ));
        assert!(matches!(
            RpcEndpoint::new("http://api.mainnet-beta.solana.com".to_owned()),
            Err(MarketDataError::InvalidUrl)
        ));

        let same = |q: &str| {
            RpcEndpoint::new(format!("https://mainnet.helius-rpc.com/?api-key={q}")).unwrap()
        };
        assert!(CrossCheckedRpc::new(same("a"), same("b")).is_err());
        let public = RpcEndpoint::new("https://api.mainnet-beta.solana.com".to_owned()).unwrap();
        assert!(CrossCheckedRpc::new(same("a"), public).is_ok());
    }
}
