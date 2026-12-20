//! The agent's profile: its name, its status (the profile's "about" line, the one the apps
//! show under the name) and its photo.
//!
//! The profile is end-to-end encrypted like a person's: whoever has an accepted conversation
//! with the agent (the agent wrote, answered or called there) holds its profile key and sees
//! the name, the status and the photo; a change reaches them right away. Someone whose
//! conversation the agent has not accepted yet (a message request, a caller of the open line
//! the agent did not answer) sees only the agent's number until then.
//!
//! A change is published at once; the people who see the profile are told about it by short
//! messages the agent sends in the background. Closing the agent right after a change leaves
//! those for its next start (their apps also look again by themselves, about once an hour).
//!
//! The photo is handled by the engine as in the apps: any JPEG, PNG, WebP, GIF (first frame)
//! or BMP up to [`MAX_PHOTO_BYTES`] is cropped to the middle square, scaled down to at most
//! 512 x 512 pixels and sent as a JPEG; anything else is refused with
//! [`crate::ErrorKind::InvalidInput`].

use std::path::{Path, PathBuf};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{Agent, Error, Result};

/// The longest name, in characters (Unicode scalar values), as in the apps.
pub const MAX_NAME_CHARS: usize = 64;
/// The longest status, in characters (Unicode scalar values), as in the apps.
pub const MAX_STATUS_CHARS: usize = 140;
/// The largest photo file the engine takes, before it is scaled down (20 MiB).
pub const MAX_PHOTO_BYTES: u64 = 20 * 1024 * 1024;

/// The agent's profile as people see it ([`Agent::profile`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Profile {
    pub name: String,
    /// The status line (the profile's "about" text); empty: none.
    pub status: String,
    /// Whether a profile photo is set.
    pub photo: bool,
}

/// A new photo, or none.
#[derive(Debug, Clone)]
enum Photo {
    Path(PathBuf),
    Bytes(Vec<u8>),
    Remove,
}

/// Several profile changes made at once ([`Agent::update_profile`]): what is not named stays
/// as it is.
///
/// ```
/// use dialog_agent::ProfileUpdate;
/// let update = ProfileUpdate::new().name("Deploy agent").status("Deploys on request").photo("logo.png");
/// # let _ = update;
/// ```
#[derive(Debug, Clone, Default)]
#[must_use]
pub struct ProfileUpdate {
    name: Option<String>,
    status: Option<String>,
    photo: Option<Photo>,
}

impl ProfileUpdate {
    pub fn new() -> Self {
        Self::default()
    }

    /// The name people see (1 to [`MAX_NAME_CHARS`] characters; spaces around it are dropped).
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// The status (at most [`MAX_STATUS_CHARS`] characters); an empty one removes it.
    pub fn status(mut self, status: impl Into<String>) -> Self {
        self.status = Some(status.into());
        self
    }

    /// Removes the status.
    pub fn clear_status(self) -> Self {
        self.status("")
    }

    /// The photo, from an image file.
    pub fn photo(mut self, path: impl AsRef<Path>) -> Self {
        self.photo = Some(Photo::Path(path.as_ref().to_path_buf()));
        self
    }

    /// The photo, from the bytes of an image file.
    pub fn photo_bytes(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.photo = Some(Photo::Bytes(bytes.into()));
        self
    }

    /// Removes the photo.
    pub fn remove_photo(mut self) -> Self {
        self.photo = Some(Photo::Remove);
        self
    }

    /// The engine's `set_profile` parameters, after the checks of the limits.
    fn params(&self) -> Result<Value> {
        let mut p = json!({});
        if let Some(name) = &self.name {
            let name = name.trim();
            if name.is_empty() {
                return Err(Error::new("invalid_input", "the name is empty"));
            }
            if name.chars().count() > MAX_NAME_CHARS {
                return Err(Error::new("invalid_input", format!("the name is longer than {MAX_NAME_CHARS} characters")));
            }
            p["name"] = json!(name);
        }
        if let Some(status) = &self.status {
            let status = status.trim();
            if status.chars().count() > MAX_STATUS_CHARS {
                return Err(Error::new("invalid_input", format!("the status is longer than {MAX_STATUS_CHARS} characters")));
            }
            p["about"] = json!(status);
        }
        match &self.photo {
            None => {}
            // An empty path is the engine's "no avatar".
            Some(Photo::Remove) => p["avatar_path"] = json!(""),
            Some(Photo::Path(path)) => {
                let meta = std::fs::metadata(path).ok().filter(|m| m.is_file());
                let Some(meta) = meta else {
                    return Err(Error::new("not_found", format!("no file at {}", path.display())));
                };
                check_size(meta.len())?;
                let path = std::path::absolute(path).unwrap_or_else(|_| path.clone());
                let path = path.to_string_lossy().to_string();
                if path.is_empty() {
                    return Err(Error::new("invalid_input", "the photo path is empty"));
                }
                p["avatar_path"] = json!(path);
            }
            Some(Photo::Bytes(bytes)) => {
                if bytes.is_empty() {
                    return Err(Error::new("invalid_input", "the photo is empty"));
                }
                check_size(bytes.len() as u64)?;
                p["avatar_data_base64"] = json!(base64::engine::general_purpose::STANDARD.encode(bytes));
            }
        }
        Ok(p)
    }

    fn is_empty(&self) -> bool {
        self.name.is_none() && self.status.is_none() && self.photo.is_none()
    }
}

fn check_size(len: u64) -> Result<()> {
    if len > MAX_PHOTO_BYTES {
        return Err(Error::new("payload_too_large", "the photo is larger than 20 MiB"));
    }
    Ok(())
}

/// The engine's profile record as a [`Profile`].
fn profile_of(v: &Value) -> Profile {
    Profile {
        name: v["name"].as_str().unwrap_or_default().to_string(),
        status: v["about"].as_str().unwrap_or_default().to_string(),
        photo: v["avatar_path"].as_str().is_some_and(|p| !p.is_empty()),
    }
}

impl Agent {
    /// The agent's profile: name, status and whether a photo is set.
    pub async fn profile(&self) -> Result<Profile> {
        Ok(profile_of(&self.rpc("get_profile", Value::Null).await?))
    }

    /// Changes several parts of the profile at once and publishes it (one change for the
    /// people who see it); returns the profile as it is now. Nothing changes when a check
    /// fails: an empty or too long name, a too long status, a photo that is missing
    /// ([`crate::ErrorKind::NotFound`]), too large ([`crate::ErrorKind::PayloadTooLarge`]) or not
    /// an image ([`crate::ErrorKind::InvalidInput`]). A network error after the checks may
    /// leave the change saved on this device but not yet seen by others: call it again.
    pub async fn update_profile(&self, update: ProfileUpdate) -> Result<Profile> {
        if update.is_empty() {
            return self.profile().await;
        }
        let params = update.params()?;
        Ok(profile_of(&self.rpc("set_profile", params).await?))
    }

    /// Changes the name people see (1 to [`MAX_NAME_CHARS`] characters).
    pub async fn set_name(&self, name: &str) -> Result<Profile> {
        self.update_profile(ProfileUpdate::new().name(name)).await
    }

    /// Sets the status, the line the apps show under the name (at most
    /// [`MAX_STATUS_CHARS`] characters); an empty one removes it.
    pub async fn set_status(&self, status: &str) -> Result<Profile> {
        self.update_profile(ProfileUpdate::new().status(status)).await
    }

    /// Removes the status.
    pub async fn clear_status(&self) -> Result<Profile> {
        self.set_status("").await
    }

    /// Sets the profile photo from an image file (see the module's notes on formats).
    pub async fn set_photo(&self, path: impl AsRef<Path>) -> Result<Profile> {
        self.update_profile(ProfileUpdate::new().photo(path)).await
    }

    /// Sets the profile photo from the bytes of an image file.
    pub async fn set_photo_bytes(&self, bytes: &[u8]) -> Result<Profile> {
        self.update_profile(ProfileUpdate::new().photo_bytes(bytes)).await
    }

    /// Removes the profile photo.
    pub async fn remove_photo(&self) -> Result<Profile> {
        self.update_profile(ProfileUpdate::new().remove_photo()).await
    }

    /// The bytes of the profile photo as people receive it (a JPEG of at most 512 x 512
    /// pixels); None: no photo.
    pub async fn photo(&self) -> Result<Option<Vec<u8>>> {
        let p = self.rpc("get_profile", Value::Null).await?;
        let Some(path) = p["avatar_path"].as_str().filter(|p| !p.is_empty()) else {
            return Ok(None);
        };
        let data = self.rpc("read_media", json!({ "path": path })).await?;
        let data = data.as_str().unwrap_or_default();
        let data = data.split_once("base64,").map_or(data, |(_, rest)| rest);
        base64::engine::general_purpose::STANDARD.decode(data).map(Some).map_err(|_| Error::new("internal", "the photo cannot be read"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_and_parameters() {
        assert_eq!(ProfileUpdate::new().name("  Ana  ").status(" busy ").params().unwrap(), json!({"name": "Ana", "about": "busy"}));
        assert_eq!(ProfileUpdate::new().clear_status().remove_photo().params().unwrap(), json!({"about": "", "avatar_path": ""}));
        assert!(ProfileUpdate::new().is_empty() && !ProfileUpdate::new().clear_status().is_empty());

        let code = |u: ProfileUpdate| u.params().unwrap_err().code;
        assert_eq!(code(ProfileUpdate::new().name("   ")), "invalid_input");
        assert_eq!(code(ProfileUpdate::new().name("é".repeat(65))), "invalid_input");
        assert!(ProfileUpdate::new().name("é".repeat(64)).params().is_ok(), "characters, not bytes");
        assert_eq!(code(ProfileUpdate::new().status("x".repeat(141))), "invalid_input");
        assert!(ProfileUpdate::new().status("x".repeat(140)).params().is_ok());
        assert_eq!(code(ProfileUpdate::new().photo("/no/such/photo.png")), "not_found");
        assert_eq!(code(ProfileUpdate::new().photo_bytes(Vec::new())), "invalid_input");
        assert_eq!(code(ProfileUpdate::new().photo_bytes(vec![0u8; MAX_PHOTO_BYTES as usize + 1])), "payload_too_large");
        assert_eq!(ProfileUpdate::new().photo_bytes(vec![1u8, 2, 3]).params().unwrap(), json!({"avatar_data_base64": "AQID"}));

        let dir = tempfile::tempdir().unwrap();
        assert_eq!(code(ProfileUpdate::new().photo(dir.path())), "not_found", "a directory is not a photo");
        let file = dir.path().join("p.png");
        std::fs::write(&file, b"png").unwrap();
        let p = ProfileUpdate::new().photo(&file).params().unwrap();
        assert!(Path::new(p["avatar_path"].as_str().unwrap()).is_absolute());
        let big = dir.path().join("big.png");
        std::fs::File::create(&big).unwrap().set_len(MAX_PHOTO_BYTES + 1).unwrap();
        assert_eq!(code(ProfileUpdate::new().photo(&big)), "payload_too_large");
    }

    #[test]
    fn engine_record() {
        let p = profile_of(&json!({"name": "Bot", "about": "Online", "avatar_path": "/m/avatar-self-1.jpg", "official": null}));
        assert_eq!(p, Profile { name: "Bot".into(), status: "Online".into(), photo: true });
        let p = profile_of(&json!({"name": "Bot", "about": "", "avatar_path": null}));
        assert_eq!((p.status.as_str(), p.photo), ("", false));
        assert_eq!(serde_json::to_value(&p).unwrap(), json!({"name": "Bot", "status": "", "photo": false}));
    }
}
