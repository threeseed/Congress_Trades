//! Return on investment since a trade was disclosed.

use crate::stocks::{price_on_or_after, DailyPrice};
use chrono::NaiveDate;

#[derive(Debug, Clone, PartialEq)]
pub struct TradeReturn {
    pub disclosure_price_date: NaiveDate,
    pub disclosure_price: f64,
    pub latest_price_date: NaiveDate,
    pub latest_price: f64,
    /// Percentage change in the stock price since disclosure.
    pub roi_pct: f64,
    /// `roi_pct` from the trader's perspective: negated for sales, since a
    /// price fall after selling is a win.
    pub directional_roi_pct: f64,
}

/// ROI from the first close on/after `disclosed` to the latest close.
pub fn compute(
    prices: &[DailyPrice],
    disclosed: NaiveDate,
    tx_type: Option<char>,
) -> Option<TradeReturn> {
    let start = price_on_or_after(prices, disclosed)?;
    let latest = prices.last()?;
    if start.close <= 0.0 {
        return None;
    }
    let roi = (latest.close / start.close - 1.0) * 100.0;
    Some(TradeReturn {
        disclosure_price_date: start.date,
        disclosure_price: start.close,
        latest_price_date: latest.date,
        latest_price: latest.close,
        roi_pct: roi,
        directional_roi_pct: if tx_type == Some('S') { -roi } else { roi },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stocks::px;

    #[test]
    fn roi_purchase_and_sale() {
        let prices = vec![
            px(2024, 1, 2, 100.0),
            px(2024, 1, 3, 110.0),
            px(2024, 6, 3, 150.0),
        ];
        // Disclosed on a non-trading day (Jan 1): use the next close.
        let d = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let p = compute(&prices, d, Some('P')).unwrap();
        assert_eq!(p.disclosure_price, 100.0);
        assert!((p.roi_pct - 50.0).abs() < 1e-9);
        assert!((p.directional_roi_pct - 50.0).abs() < 1e-9);
        let s = compute(&prices, d, Some('S')).unwrap();
        assert!((s.directional_roi_pct + 50.0).abs() < 1e-9);
    }

    #[test]
    fn roi_missing_data() {
        let prices = vec![px(2024, 1, 2, 100.0)];
        assert!(compute(&prices, NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(), None).is_none());
        assert!(compute(&[], NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(), None).is_none());
    }
}
