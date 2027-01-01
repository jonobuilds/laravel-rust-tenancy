//! Emails sent as the current tenant: from its own address, with its own reply address, whether
//! they're sent at once or queued.
//!
//! [`from_tenant`] wraps any mailable, and reads the sender the tenant chose with
//! [`settings::set_mail_from`](crate::settings::set_mail_from) and
//! [`settings::set_mail_reply_to`](crate::settings::set_mail_reply_to):
//!
//! ```no_run
//! use laravel::mail::{self, Message};
//! use laravel_rust_tenancy::mail::from_tenant;
//!
//! # async fn example() -> laravel::Result<()> {
//! // Inside a tenant scope:
//! let invoice = from_tenant(Message::new().subject("Your invoice").text("…")).await?;
//! mail::to("ada@example.com").queue(invoice).await?;
//! # Ok(()) }
//! ```
//!
//! **A queued email keeps the tenant's sender.** Laravel builds and renders a queued email when
//! it's queued, in the tenant's scope, and its worker only delivers it, outside any tenant. An
//! attachment read from a disk is read on the worker, so name its full path with
//! [`storage::path`](crate::storage::path).

use laravel::mail::{Address, Mailable, Message};

use crate::settings;

/// `mailable`, sent from the current tenant's own address and with its own reply address. What the
/// tenant hasn't set stays as `mailable` has it. A sender the tenant set replaces the mailable's.
///
/// # Errors
///
/// [`TenancyError::NoTenant`](crate::TenancyError::NoTenant) outside a tenant scope, and as
/// [`settings::mail_from`].
pub async fn from_tenant<M: Mailable>(mailable: M) -> laravel::Result<FromTenant<M>> {
    Ok(FromTenant {
        mailable,
        from: settings::own_mail_from().await?,
        reply_to: settings::mail_reply_to().await?,
    })
}

/// A mailable with a tenant's sender: see [`from_tenant`]. In tests, a mail fake records it under
/// this type: `mail.assert_queued::<FromTenant<Invoice>>()`.
#[derive(Debug, Clone)]
pub struct FromTenant<M> {
    mailable: M,
    from: Option<Address>,
    reply_to: Option<Address>,
}

impl<M> FromTenant<M> {
    /// The mailable that was wrapped.
    pub const fn mailable(&self) -> &M {
        &self.mailable
    }
}

impl<M: Mailable> Mailable for FromTenant<M> {
    fn build(&self) -> laravel::Result<Message> {
        let mut message = self.mailable.build()?;
        if let Some(from) = &self.from {
            message = message.from(from.clone());
        }
        if let Some(reply_to) = &self.reply_to {
            message = message.reply_to(reply_to.clone());
        }
        Ok(message)
    }
}
