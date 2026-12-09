//! Supermicro's web KVM (X10 and X11 boards, ATEN firmware): what the BMC's
//! own HTML5 viewer does to open it.
//!
//! 1. `POST /cgi/login.cgi` with the user and password, each base64-encoded,
//!    gives the `SID` session cookie.
//! 2. The HTML5 iKVM page (`man_ikvm_html5_bootstrap`) holds a one-session
//!    token in its `entry_value` field.
//! 3. A WebSocket on `/` of the same host carries ATEN's RFB, logged in with
//!    that token ([`super::aten`]).
//! 4. `/cgi/logout.cgi` ends the web session once the console closes.
//!
//! A BMC whose page has no token is a firmware this does not know, and is
//! refused as such.

use zeroize::Zeroizing;

use super::aten::{self, Wire};
use super::{Bmc, Error, Https, Identity, Options, base64};

const LOGIN: &str = "/cgi/login.cgi";
const KVM_PAGE: &str = "/cgi/url_redirect.cgi?url_name=man_ikvm_html5_bootstrap";
const LOGOUT: &str = "/cgi/logout.cgi";

/// Ends the web session.
pub(super) struct Logout {
    https: Https,
    sid: Zeroizing<String>,
}

impl Logout {
    pub(super) async fn run(self) {
        let cookie = Zeroizing::new(format!("SID={}", self.sid.as_str()));
        let _ = self
            .https
            .request("GET", LOGOUT, &[("Cookie", cookie.as_str())], &[])
            .await;
    }
}

fn form_value(text: &str) -> Zeroizing<String> {
    let encoded = base64(text.as_bytes());
    Zeroizing::new(url::form_urlencoded::byte_serialize(encoded.as_bytes()).collect())
}

async fn login(https: &Https, user: &str, password: &str) -> Result<Zeroizing<String>, Error> {
    let body = Zeroizing::new(format!(
        "name={}&pwd={}&check=00",
        form_value(user).as_str(),
        form_value(password).as_str()
    ));
    let reply = https
        .request(
            "POST",
            LOGIN,
            &[("Content-Type", "application/x-www-form-urlencoded")],
            body.as_bytes(),
        )
        .await?;
    if reply.status != 200 {
        return Err(Error::Status(reply.status, LOGIN));
    }
    reply.cookie("SID").ok_or(Error::Auth)
}

/// The token in the KVM page's `entry_value` field.
fn token_of(page: &[u8]) -> Option<Zeroizing<String>> {
    let page = std::str::from_utf8(page).ok()?;
    let at = page.find("entry_value")?;
    let rest = &page[at..];
    let tag_end = rest.find('>').unwrap_or(rest.len());
    let tag = &rest[..tag_end];
    let value = &tag[tag.find("value=")? + "value=".len()..];
    let value = value.trim_start();
    let token: &str = match value.chars().next()? {
        q @ ('"' | '\'') => value[1..].split(q).next()?,
        _ => value
            .split(|c: char| c.is_whitespace() || c == '/' || c == '>')
            .next()?,
    };
    (!token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic()))
        .then(|| Zeroizing::new(token.to_string()))
}

pub(super) async fn connect(
    https: &Https,
    opts: &Options,
    password: &str,
    identity: &Identity,
    status: impl Fn(&str),
) -> Result<Bmc, Error> {
    status("logging in to the BMC");
    let sid = login(https, &opts.user, password).await?;
    let logout = Logout {
        https: https.clone(),
        sid: sid.clone(),
    };
    let cookie = Zeroizing::new(format!("SID={}", sid.as_str()));
    let opened = async {
        status("opening the BMC's KVM");
        let reply = https
            .request("GET", KVM_PAGE, &[("Cookie", cookie.as_str())], &[])
            .await?;
        if reply.status != 200 {
            return Err(Error::Status(reply.status, "the HTML5 KVM page"));
        }
        let token = token_of(&reply.body).ok_or_else(|| {
            Error::Unsupported(format!(
                "unsupported BMC firmware ({}): its web interface has no HTML5 KVM that console knows",
                identity.describe()
            ))
        })?;
        let origin = format!("https://{}", https.authority());
        let ws = https
            .websocket("/", &[("Cookie", cookie.as_str()), ("Origin", &origin)])
            .await?;
        let mut wire = Wire::new(ws);
        let init = aten::handshake(&mut wire, &token).await?;
        Ok((wire, init))
    }
    .await;
    match opened {
        Ok((wire, init)) => {
            let mut name = format!("BMC {} ({})", opts.host, identity.describe());
            if !init.name.is_empty() && init.name.len() <= 64 {
                name = format!("{name}: {}", super::tidy(&init.name));
            }
            Ok(Bmc::start(name, wire, logout))
        }
        Err(e) => {
            logout.run().await;
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_token_is_found_in_the_kvm_page() {
        let page = br#"<input type="hidden" id="entry_value" value=AbC123xyz>"#;
        assert_eq!(token_of(page).unwrap().as_str(), "AbC123xyz");
        let page = br#"<input id='entry_value' name="x" value="Q-w_e.r" />"#;
        assert_eq!(token_of(page).unwrap().as_str(), "Q-w_e.r");
        assert!(token_of(b"<input id=\"entry_value\" value=\"\">").is_none());
        assert!(token_of(b"<html>login</html>").is_none());
    }

    #[test]
    fn credentials_are_base64_then_form_encoded() {
        // "ADMIN" and a password with characters that base64 and the form
        // encoding both touch.
        assert_eq!(form_value("ADMIN").as_str(), "QURNSU4%3D");
        assert_eq!(form_value("??>").as_str(), "Pz8%2B");
    }
}
