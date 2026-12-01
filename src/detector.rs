// Shared order-request types. The old PriceDetector momentum strategy was removed in 2.7.0.

#[derive(Debug, Clone)]
pub struct BuyOpportunity {
    pub condition_id: String,    // Market condition ID (BTC or ETH)
    pub token_id: String,        // Token ID for the token we're buying
    pub token_type: TokenType,   // Type of token (BTC Up, BTC Down, ETH Up, ETH Down)
    pub bid_price: f64,          // BID price for the token we're buying
    pub expected_edge_bps: f64,  // Expected edge after fees/buffers
    pub expected_fill_prob: f64, // Estimated fill probability at quoted limit
    pub period_timestamp: u64,
    pub time_remaining_seconds: u64,
    pub time_elapsed_seconds: u64, // How many seconds have elapsed in this period
    pub use_market_order: bool,    // If true, use market order; if false, use limit order
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TokenType {
    BtcUp,
    BtcDown,
    EthUp,
    EthDown,
    SolanaUp,
    SolanaDown,
    XrpUp,
    XrpDown,
}

impl TokenType {
    pub fn display_name(&self) -> &str {
        match self {
            TokenType::BtcUp => "BTC Up",
            TokenType::BtcDown => "BTC Down",
            TokenType::EthUp => "ETH Up",
            TokenType::EthDown => "ETH Down",
            TokenType::SolanaUp => "SOL Up",
            TokenType::SolanaDown => "SOL Down",
            TokenType::XrpUp => "XRP Up",
            TokenType::XrpDown => "XRP Down",
        }
    }

    /// Get the opposite token type (Up <-> Down)
    pub fn opposite(&self) -> TokenType {
        match self {
            TokenType::BtcUp => TokenType::BtcDown,
            TokenType::BtcDown => TokenType::BtcUp,
            TokenType::EthUp => TokenType::EthDown,
            TokenType::EthDown => TokenType::EthUp,
            TokenType::SolanaUp => TokenType::SolanaDown,
            TokenType::SolanaDown => TokenType::SolanaUp,
            TokenType::XrpUp => TokenType::XrpDown,
            TokenType::XrpDown => TokenType::XrpUp,
        }
    }
}
