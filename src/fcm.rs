use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use serde::Serialize;
use serde_json::json;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Serialize)]
struct ServiceAccountClaims<'a> {
    iss: &'a str,
    scope: &'a str,
    aud: &'a str,
    iat: u64,
    exp: u64,
}

struct FcmCreds {
    project_id: String,
    client_email: String,
    private_key: String,
}

fn load_creds() -> Option<FcmCreds> {
    if let (Ok(project_id), Ok(client_email), Ok(private_key)) = (
        std::env::var("FCM_PROJECT_ID"),
        std::env::var("FCM_CLIENT_EMAIL"),
        std::env::var("FCM_PRIVATE_KEY"),
    ) {
        let project_id = project_id.trim().to_string();
        let client_email = client_email.trim().to_string();
        let private_key = private_key.replace("\\n", "\n").trim().to_string();
        if !project_id.is_empty() && !client_email.is_empty() && !private_key.is_empty() {
            return Some(FcmCreds {
                project_id,
                client_email,
                private_key,
            });
        }
    }
    if let Ok(raw) = std::env::var("FCM_SERVICE_ACCOUNT_JSON") {
        let v: serde_json::Value = serde_json::from_str(raw.trim()).ok()?;
        let project_id = v.get("project_id")?.as_str()?.trim().to_string();
        let client_email = v.get("client_email")?.as_str()?.trim().to_string();
        let private_key = v.get("private_key")?.as_str()?.replace("\\n", "\n").trim().to_string();
        if !project_id.is_empty() && !client_email.is_empty() && !private_key.is_empty() {
            return Some(FcmCreds {
                project_id,
                client_email,
                private_key,
            });
        }
    }
    None
}

async fn fetch_access_token(http: &reqwest::Client, creds: &FcmCreds) -> Option<String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    let claims = ServiceAccountClaims {
        iss: &creds.client_email,
        scope: "https://www.googleapis.com/auth/firebase.messaging",
        aud: "https://oauth2.googleapis.com/token",
        iat: now,
        exp: now + 3600,
    };
    let key = EncodingKey::from_rsa_pem(creds.private_key.as_bytes())
        .map_err(|e| tracing::warn!("FCM invalid RSA private key: {e}"))
        .ok()?;
    let jwt = encode(&Header::new(Algorithm::RS256), &claims, &key)
        .map_err(|e| tracing::warn!("FCM JWT sign failed: {e}"))
        .ok()?;

    let resp = http
        .post("https://oauth2.googleapis.com/token")
        .form(&[
            ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
            ("assertion", jwt.as_str()),
        ])
        .send()
        .await
        .map_err(|e| tracing::warn!("FCM OAuth token request failed: {e}"))
        .ok()?;
    let body: serde_json::Value = resp.json().await.ok()?;
    body.get("access_token")?.as_str().map(|s| s.to_string())
}

/// Sends a high-priority FCM HTTP v1 push notification for account approval/rejection.
pub async fn send_approval_push(
    http: reqwest::Client,
    device_token: String,
    email: String,
    approved: bool,
) {
    let Some(creds) = load_creds() else {
        tracing::warn!("FCM credentials not configured; skipping push for {email}");
        return;
    };
    let Some(access_token) = fetch_access_token(&http, &creds).await else {
        tracing::warn!("FCM OAuth access token unavailable; skipping push for {email}");
        return;
    };

    let (status, title, body) = if approved {
        (
            "approved",
            "Registration Approved",
            format!("Your Vuro account ({email}) is approved. Tap to sign in."),
        )
    } else {
        (
            "rejected",
            "Registration Declined",
            format!("The admin declined your registration request for {email}."),
        )
    };

    let url = format!(
        "https://fcm.googleapis.com/v1/projects/{}/messages:send",
        creds.project_id
    );
    let payload = json!({
        "message": {
            "token": device_token,
            "notification": {
                "title": title,
                "body": body,
            },
            "data": {
                "status": status,
                "title": title,
                "body": body,
                "email": email,
            },
            "android": {
                "priority": "HIGH",
                "notification": {
                    "channel_id": "vuro_approval_status",
                }
            }
        }
    });

    match http
        .post(&url)
        .bearer_auth(access_token)
        .json(&payload)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            tracing::info!("FCM push sent ({status}) for {email}");
        }
        Ok(resp) => {
            let status_code = resp.status();
            let err_body = resp.text().await.unwrap_or_default();
            tracing::warn!("FCM push failed ({status_code}) for {email}: {err_body}");
        }
        Err(e) => {
            tracing::warn!("FCM push HTTP error for {email}: {e}");
        }
    }
}
