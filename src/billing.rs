use crate::subscription::{Billing, Plan, billing_time};
use serde_json::Value;
use std::{
    collections::HashMap,
    ffi::c_void,
    ptr::{null, null_mut},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Networking::WinHttp::*,
        Security::Cryptography::{CRYPT_STRING_BASE64URI, CryptStringToBinaryA},
    },
    core::w,
};

const MAX_RESPONSE: usize = 64 * 1024;
static CHECKED: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Mutex::default);

pub fn due(key: &str) -> bool {
    let Ok(mut checked) = CHECKED.lock() else {
        return false;
    };
    let now = Instant::now();
    checked.retain(|_, next| *next > now);
    if checked.contains_key(key) {
        return false;
    }
    checked.insert(key.to_owned(), now + Duration::from_secs(3600));
    true
}

pub fn read(auth: &Value, plan: Option<Plan>) -> Option<Billing> {
    if !matches!(
        auth["authMethod"].as_str(),
        Some("chatgpt" | "chatgptAuthTokens")
    ) {
        return None;
    }
    let bearer = auth["authToken"].as_str()?;
    if bearer.len() > 32 * 1024
        || !bearer
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        return None;
    }
    let claims = auth_claims(bearer)?;
    let account = claim_id(&claims, "chatgpt_account_id")?;
    let account = account.to_owned();
    from_reply(&request(bearer, &account)?, &account, plan)
}

pub fn usage_id(auth: &Value) -> Option<String> {
    if !matches!(
        auth["authMethod"].as_str(),
        Some("chatgpt" | "chatgptAuthTokens")
    ) {
        return None;
    }
    let claims = auth_claims(auth["authToken"].as_str()?)?;
    crate::token_usage::identity(
        claim_id(&claims, "chatgpt_account_id")?,
        claim_id(&claims, "chatgpt_user_id")?,
    )
}

fn auth_claims(bearer: &str) -> Option<Value> {
    if bearer.len() > 32 * 1024 {
        return None;
    }
    let mut parts = bearer.split('.');
    parts.next()?;
    let payload = parts.next()?;
    if parts.next()?.is_empty() || parts.next().is_some() {
        return None;
    }
    let mut bytes = vec![0; payload.len()];
    let mut size = bytes.len() as u32;
    let decoded = unsafe {
        CryptStringToBinaryA(
            payload.as_ptr(),
            payload.len() as u32,
            CRYPT_STRING_BASE64URI,
            bytes.as_mut_ptr(),
            &mut size,
            null_mut(),
            null_mut(),
        )
    };
    let claims = (decoded != 0)
        .then(|| serde_json::from_slice::<Value>(&bytes[..size as usize]).ok())
        .flatten();
    bytes.fill(0);
    claims?
        .as_object_mut()?
        .remove("https://api.openai.com/auth")
}

fn claim_id<'a>(claims: &'a Value, key: &str) -> Option<&'a str> {
    let id = claims[key].as_str()?;
    (!id.is_empty()
        && id.len() <= 100
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)))
    .then_some(id)
}

fn from_reply(reply: &Value, account: &str, plan: Option<Plan>) -> Option<Billing> {
    if reply["account_id"].as_str().is_some_and(|id| id != account) {
        return None;
    }
    let billing_plan = Plan::parse(&reply["plan_type"]);
    if billing_plan == Some(Plan::Free) || plan == Some(Plan::Free) {
        return None;
    }
    Some(Billing {
        until: billing_time(reply["active_until"].as_str()?)?,
        renews: reply["will_renew"].as_bool(),
    })
}

struct Handle(*mut c_void);
impl Handle {
    fn checked(raw: *mut c_void) -> Option<Self> {
        (!raw.is_null()).then(|| Self(raw))
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { WinHttpCloseHandle(self.0) };
    }
}

fn request(bearer: &str, account: &str) -> Option<Value> {
    let path = crate::store::wide(std::ffi::OsStr::new(&format!(
        "/backend-api/subscriptions?account_id={account}"
    )));
    let agent = crate::store::wide(std::ffi::OsStr::new(concat!(
        "GPTSwap/",
        env!("CARGO_PKG_VERSION")
    )));
    unsafe {
        let session = Handle::checked(WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            null(),
            null(),
            0,
        ))?;
        if WinHttpSetTimeouts(session.0, 2000, 3500, 3500, 4500) == 0 {
            return None;
        }
        let connection = Handle::checked(WinHttpConnect(session.0, w!("chatgpt.com"), 443, 0))?;
        let request = Handle::checked(WinHttpOpenRequest(
            connection.0,
            w!("GET"),
            path.as_ptr(),
            w!("HTTP/1.1"),
            null(),
            null(),
            WINHTTP_FLAG_SECURE,
        ))?;
        let flags = WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_COOKIES;
        if WinHttpSetOption(
            request.0,
            WINHTTP_OPTION_DISABLE_FEATURE,
            (&flags as *const u32).cast(),
            4,
        ) == 0
        {
            return None;
        }
        let mut headers: Vec<u16> = "Accept: application/json\r\nAuthorization: Bearer "
            .encode_utf16()
            .collect();
        headers.extend(bearer.encode_utf16());
        headers.extend("\r\nChatGPT-Account-ID: ".encode_utf16());
        headers.extend(account.encode_utf16());
        headers.extend("\r\n".encode_utf16());
        let sent = WinHttpSendRequest(
            request.0,
            headers.as_ptr(),
            headers.len() as u32,
            null(),
            0,
            0,
            0,
        );
        headers.fill(0);
        if sent == 0 || WinHttpReceiveResponse(request.0, null_mut()) == 0 {
            return None;
        }
        let mut status = 0_u32;
        let mut size = 4_u32;
        if WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            null(),
            (&mut status as *mut u32).cast(),
            &mut size,
            null_mut(),
        ) == 0
            || status != 200
        {
            return None;
        }
        let mut bytes = Vec::new();
        let mut part = [0_u8; 4096];
        loop {
            let mut read = 0;
            if WinHttpReadData(
                request.0,
                part.as_mut_ptr().cast(),
                part.len() as u32,
                &mut read,
            ) == 0
            {
                return None;
            }
            if read == 0 {
                return serde_json::from_slice(&bytes).ok();
            }
            if bytes.len() + read as usize > MAX_RESPONSE {
                return None;
            }
            bytes.extend_from_slice(&part[..read as usize]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn billing_uses_the_timestamp_from_the_matching_paid_account() {
        let reply = json!({"account_id": "a", "plan_type": "plus", "active_until": "2027-01-03T01:02:03.014+03:00", "will_renew": true});
        let date = from_reply(&reply, "a", Some(Plan::Plus)).unwrap();
        assert_eq!(date.renews, Some(true));
        assert_eq!(Some(date.until), billing_time("2027-01-02T22:02:03Z"));
        assert!(from_reply(&reply, "b", Some(Plan::Plus)).is_none());
        assert!(from_reply(&reply, "a", Some(Plan::Free)).is_none());
        assert!(from_reply(&json!({"active_until":"2027-02-30T12:00:00Z"}), "a", None).is_none());
        assert!(from_reply(&json!({"resets_at": 1}), "a", None).is_none());
    }
}
