use crate::{i18n::tr, subscription::Date, update};
use serde::{Deserialize, Serialize};
use std::io;

pub const CURRENCIES: &[&str] = &[
    "USD", "EUR", "UAH", "RUB", "PLN", "GBP", "KZT", "BYN", "GEL", "TRY", "CZK", "CHF", "SEK",
    "NOK", "CAD", "AUD", "CNY", "HKD", "JPY", "KRW", "INR", "AED", "THB", "BRL", "MXN", "ARS",
];
const RATE_SCALE: u64 = 1_000_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quote {
    pub rate: u64,
    pub day: Date,
}

impl Quote {
    pub fn rate_text(self) -> String {
        let ratio = self.rate as f64 / RATE_SCALE as f64;
        format!("{ratio:.9}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Pair {
    pub currency: String,
    pub purchase_day: Date,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Purchase {
    pub amount: u64,
    pub pair: Pair,
    pub quote: Option<Quote>,
}

impl Purchase {
    pub fn usd_cents(&self) -> Option<u64> {
        if self.pair.currency == "USD" || self.amount == 0 {
            return Some(self.amount);
        }
        let rate = self.quote?.rate;
        if rate == 0 {
            return None;
        }
        let scale = u128::from(RATE_SCALE);
        ((u128::from(self.amount) * u128::from(rate) + scale / 2) / scale)
            .try_into()
            .ok()
    }
}

pub fn parse_amount(value: &str) -> Result<Option<u64>, &'static str> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    let error = tr(
        "Enter a nonnegative amount with up to two decimal places.",
        "Введите сумму от нуля с точностью до двух знаков после запятой.",
    );
    let (whole, fractional) = value.split_once(['.', ',']).unwrap_or((value, ""));
    let digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    if whole.len() > 9
        || fractional.len() > 2
        || !digits(whole)
        || !digits(fractional)
        || (whole.is_empty() && fractional.is_empty())
    {
        return Err(error);
    }
    let major: u64 = if whole.is_empty() {
        0
    } else {
        whole.parse().map_err(|_| error)?
    };
    let minor: u64 = if fractional.is_empty() {
        0
    } else {
        fractional.parse().map_err(|_| error)?
    };
    Ok(Some(
        major * 100
            + if fractional.len() == 1 {
                minor * 10
            } else {
                minor
            },
    ))
}

pub fn amount(cents: u64) -> String {
    format!("{}.{:02}", cents / 100, cents % 100)
}

pub fn dollars(cents: u64) -> String {
    format!("${}", amount(cents))
}

pub fn rate(pair: &Pair) -> io::Result<Quote> {
    let failure = tr("Exchange rate unavailable", "Курс недоступен");
    if !CURRENCIES.contains(&pair.currency.as_str()) || pair.currency == "USD" {
        return Err(io::Error::other(failure));
    }
    let url = format!(
        "https://api.frankfurter.dev/v2/rate/{}/USD?date={}",
        pair.currency, pair.purchase_day
    );
    let bytes = update::fetch(&url, 16 * 1024, "7", failure)?;
    let reply: serde_json::Value = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    read_quote(pair, &reply).ok_or_else(|| io::Error::other(failure))
}

fn read_quote(pair: &Pair, value: &serde_json::Value) -> Option<Quote> {
    let day = value["date"].as_str()?.parse().ok()?;
    let rate = value["rate"].as_f64()?;
    if value["base"].as_str()? != pair.currency
        || value["quote"].as_str()? != "USD"
        || day > pair.purchase_day
        || !rate.is_finite()
        || !(0.5 / RATE_SCALE as f64..=1_000.0).contains(&rate)
    {
        return None;
    }
    Some(Quote {
        rate: (rate * RATE_SCALE as f64).round() as u64,
        day,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn converts_once_to_dollar_cents_and_keeps_original_amount() {
        let pair = Pair {
            currency: "EUR".into(),
            purchase_day: "2026-12-17".parse().unwrap(),
        };
        let quote = read_quote(
            &pair,
            &json!({"base":"EUR","quote":"USD","date":"2026-12-16","rate":1.0722}),
        )
        .unwrap();
        let mut purchase = Purchase {
            amount: parse_amount("19,99").unwrap().unwrap(),
            pair,
            quote: Some(quote),
        };
        assert_eq!(purchase.usd_cents(), Some(2143));
        assert_eq!(amount(purchase.amount), "19.99");
        purchase.quote = None;
        assert_eq!(purchase.usd_cents(), None);
        assert_eq!(parse_amount(" ").unwrap(), None);
        assert_eq!(parse_amount("0").unwrap(), Some(0));
        assert!(parse_amount("0.009").is_err());
        assert!(parse_amount("-1").is_err());
    }
}
