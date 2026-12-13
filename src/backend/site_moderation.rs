use super::moderation::{self, Error};
use crate::{
    directory::management::SiteEdit,
    moderation::sites::{Action, DeleteRequest, Request},
};
use uuid::Uuid;

pub struct Command {
    pub id: Uuid,
    pub revision: i64,
    pub action: Action,
    pub note: String,
    pub tags: Option<Vec<String>>,
}
impl TryFrom<Request> for Command {
    type Error = Error;
    fn try_from(r: Request) -> Result<Self, Error> {
        let note = super::community::text(r.note, 1000, true).map_err(|_| Error::Invalid)?;
        if r.revision < 0 || note.len() > 4000 {
            return Err(Error::Invalid);
        }
        let tags = if let Action::Tags(tags) = &r.action {
            Some(
                super::site_management::validate_edit(SiteEdit {
                    tags: tags.clone(),
                    ..Default::default()
                })
                .map_err(|_| Error::Invalid)?
                .tags,
            )
        } else {
            None
        };
        Ok(Self {
            id: moderation::id(&r.id)?,
            revision: r.revision,
            action: r.action,
            note,
            tags,
        })
    }
}

/// Deliberately separate from ordinary site edits: the domain is an exact,
/// case-sensitive confirmation string, never a normalized lookup key.
pub struct DeleteCommand {
    pub id: Uuid,
    pub revision: i64,
    pub domain: String,
    pub note: String,
}

impl TryFrom<DeleteRequest> for DeleteCommand {
    type Error = Error;

    fn try_from(request: DeleteRequest) -> Result<Self, Error> {
        if !request.confirmed
            || request.revision < 0
            || request.domain.is_empty()
            || request.domain.len() > 253
            || request.domain.chars().any(char::is_control)
        {
            return Err(Error::Invalid);
        }
        let note = super::community::text(request.note, 1000, true).map_err(|_| Error::Invalid)?;
        if note.len() > 4000 {
            return Err(Error::Invalid);
        }
        Ok(Self {
            id: moderation::id(&request.id)?,
            revision: request.revision,
            domain: request.domain,
            note,
        })
    }
}
pub fn query(value: &str) -> Result<String, Error> {
    let value = value.trim();
    if value.len() > 512 || value.chars().count() > 128 || value.chars().any(char::is_control) {
        return Err(Error::Invalid);
    }
    Ok(value.to_owned())
}
pub enum Visibility {
    All,
    Visible,
    Hidden,
    ForceHidden,
    Closed,
}
pub fn filter(value: &str) -> Result<Visibility, Error> {
    match value {
        "all" => Ok(Visibility::All),
        "visible" => Ok(Visibility::Visible),
        "hidden" => Ok(Visibility::Hidden),
        "force_hidden" => Ok(Visibility::ForceHidden),
        "closed" => Ok(Visibility::Closed),
        _ => Err(Error::Invalid),
    }
}
pub enum Order {
    Domain,
    Recent,
    Users,
}
pub fn order(value: &str) -> Result<Order, Error> {
    match value {
        "domain" => Ok(Order::Domain),
        "recent" => Ok(Order::Recent),
        "users" => Ok(Order::Users),
        _ => Err(Error::Invalid),
    }
}
