use crate::async_io::{Deadline, callback};
use anyhow::{Result, bail};
use libsecret::{Schema, SchemaAttributeType, SchemaFlags, SearchFlags};

fn schema() -> Schema {
    Schema::new(
        "io.github.melashri.Hntfy.Credential",
        SchemaFlags::NONE,
        [("id", SchemaAttributeType::String)].into(),
    )
}

#[derive(Debug, thiserror::Error)]
pub enum LookupError {
    #[error("Credentials are missing from the desktop keyring. Update them in topic settings.")]
    Missing,
    #[error("Could not read the desktop keyring: {0}")]
    Unavailable(#[from] glib::Error),
}

pub async fn load(id: &str, cancellable: &gio::Cancellable) -> Result<glib::GString, LookupError> {
    let schema = schema();
    callback(|done| {
        libsecret::password_lookup(Some(&schema), [("id", id)].into(), Some(cancellable), done)
    })
    .await?
    .ok_or(LookupError::Missing)
}

pub async fn save(id: &str, label: &str, value: &str) -> Result<()> {
    if value.contains('\0') {
        bail!("The credential contains a NUL character.");
    }
    let schema = schema();
    let cancel = gio::Cancellable::new();
    let deadline = Deadline::new(&cancel, 30);
    let label = format!("Hntfy — {label}");
    let result = callback(|done| {
        libsecret::password_store(
            Some(&schema),
            [("id", id)].into(),
            Some(libsecret::COLLECTION_DEFAULT),
            &label,
            value,
            Some(&cancel),
            done,
        )
    })
    .await;
    if result.is_err() && deadline.expired() {
        bail!("The desktop keyring did not respond in time. Unlock it and try again.");
    }
    Ok(result?)
}

pub async fn remove(id: &str) -> Result<()> {
    let schema = schema();
    let cancel = gio::Cancellable::new();
    let _deadline = Deadline::new(&cancel, 8);
    callback(|done| {
        libsecret::password_clear(Some(&schema), [("id", id)].into(), Some(&cancel), done)
    })
    .await?;
    let remaining = callback(|done| {
        libsecret::password_search(
            Some(&schema),
            [("id", id)].into(),
            SearchFlags::ALL,
            Some(&cancel),
            done,
        )
    })
    .await?;
    if !remaining.is_empty() {
        bail!("Unlock the desktop keyring to finish removing the saved credentials.");
    }
    Ok(())
}
