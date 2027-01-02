//! The closed set of WEEX endpoints this crate can call.

/// HTTP method of an allowlisted endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Method {
    Get,
    Post,
    Delete,
}

impl Method {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Delete => "DELETE",
        }
    }
}

impl From<Method> for reqwest::Method {
    fn from(method: Method) -> Self {
        match method {
            Method::Get => Self::GET,
            Method::Post => Self::POST,
            Method::Delete => Self::DELETE,
        }
    }
}

// One table defines the enum, `ALL` and every property, so `ALL` cannot miss
// a variant.
macro_rules! endpoints {
    ($($name:ident => $method:ident $path:literal, signed: $signed:literal, mutates: $mutates:literal;)*) => {
        /// Every WEEX endpoint the client can call. Nothing else is reachable.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) enum Endpoint { $($name),* }

        impl Endpoint {
            #[cfg(test)]
            pub(crate) const ALL: &'static [Endpoint] = &[$(Endpoint::$name),*];

            pub(crate) fn method(self) -> Method {
                match self { $(Self::$name => Method::$method),* }
            }

            pub(crate) fn path(self) -> &'static str {
                match self { $(Self::$name => $path),* }
            }

            /// Private endpoint: needs the signed `ACCESS-*` headers.
            pub(crate) fn signed(self) -> bool {
                match self { $(Self::$name => $signed),* }
            }

            /// Changes account state. A failed send of such a request may
            /// leave its outcome unknown.
            pub(crate) fn mutates(self) -> bool {
                match self { $(Self::$name => $mutates),* }
            }
        }
    };
}

endpoints! {
    ServerTime => Get "/capi/v3/market/time", signed: false, mutates: false;
    ExchangeInfo => Get "/capi/v3/market/exchangeInfo", signed: false, mutates: false;
    RiskLimits => Get "/capi/v3/market/riskLimits", signed: false, mutates: false;
    BookTicker => Get "/capi/v3/market/ticker/bookTicker", signed: false, mutates: false;
    Balance => Get "/capi/v3/account/balance", signed: true, mutates: false;
    Positions => Get "/capi/v3/account/position/allPosition", signed: true, mutates: false;
    SymbolConfig => Get "/capi/v3/account/symbolConfig", signed: true, mutates: false;
    OpenOrders => Get "/capi/v3/openOrders", signed: true, mutates: false;
    OpenAlgoOrders => Get "/capi/v3/openAlgoOrders", signed: true, mutates: false;
    OrderInfo => Get "/capi/v3/order", signed: true, mutates: false;
    OrderHistory => Get "/capi/v3/order/history", signed: true, mutates: false;
    PlaceOrder => Post "/capi/v3/order", signed: true, mutates: true;
    PlaceTpSlOrder => Post "/capi/v3/placeTpSlOrder", signed: true, mutates: true;
    ModifyTpSlOrder => Post "/capi/v3/modifyTpSlOrder", signed: true, mutates: true;
    CancelOrder => Delete "/capi/v3/order", signed: true, mutates: true;
    CancelAlgoOrder => Delete "/capi/v3/algoOrder", signed: true, mutates: true;
    ClosePosition => Post "/capi/v3/closePositions", signed: true, mutates: true;
    SetLeverage => Post "/capi/v3/account/leverage", signed: true, mutates: true;
    SetMarginType => Post "/capi/v3/account/marginType", signed: true, mutates: true;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn allowlist_has_no_fund_movement_or_account_admin_paths() {
        for endpoint in Endpoint::ALL {
            let path = endpoint.path().to_ascii_lowercase();
            assert!(path.starts_with("/capi/v3/"), "{path}");
            for forbidden in [
                "withdraw", "transfer", "sub", "wallet", "deposit", "broker", "copy", "apikey",
                "margin/", "adjust",
            ] {
                assert!(!path.contains(forbidden), "{path} contains {forbidden}");
            }
        }
    }

    #[test]
    fn allowlist_is_exactly_the_reviewed_set() {
        let calls: HashSet<_> = Endpoint::ALL
            .iter()
            .map(|e| (e.method().as_str(), e.path()))
            .collect();
        assert_eq!(calls.len(), Endpoint::ALL.len(), "duplicate endpoint");
        let mutating: HashSet<_> = Endpoint::ALL
            .iter()
            .filter(|e| e.mutates())
            .map(|e| (e.method().as_str(), e.path()))
            .collect();
        let expected: HashSet<_> = [
            ("POST", "/capi/v3/order"),
            ("POST", "/capi/v3/placeTpSlOrder"),
            ("POST", "/capi/v3/modifyTpSlOrder"),
            ("DELETE", "/capi/v3/order"),
            ("DELETE", "/capi/v3/algoOrder"),
            ("POST", "/capi/v3/closePositions"),
            ("POST", "/capi/v3/account/leverage"),
            ("POST", "/capi/v3/account/marginType"),
        ]
        .into_iter()
        .collect();
        assert_eq!(mutating, expected);
        // Every mutation and every account read is signed.
        for endpoint in Endpoint::ALL {
            if !endpoint.path().starts_with("/capi/v3/market/") {
                assert!(endpoint.signed(), "{endpoint:?}");
            }
        }
    }
}
