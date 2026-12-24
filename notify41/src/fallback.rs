use std::sync::Arc;

use super::Banner;
use super::Event;
use super::Result;

#[derive(Clone)]
pub struct Id {
    owner: Arc<()>,
    identity: Arc<()>,
}

impl PartialEq for Id {
    fn eq(
        &self,
        other: &Self,
    ) -> bool {
        Arc::ptr_eq(&self.identity, &other.identity)
    }
}

impl Eq for Id {}

#[derive(Default)]
pub struct Service {
    owner: Arc<()>,
}

impl Service {
    pub fn is_current(
        &self,
        id: &Id,
    ) -> bool {
        Arc::ptr_eq(&self.owner, &id.owner)
    }

    pub async fn next_event(&mut self) -> Option<Event> {
        std::future::pending().await
    }

    pub async fn show(
        &mut self,
        previous: Option<Id>,
        _banner: Banner,
    ) -> Result<Id> {
        Ok(previous
            .filter(|id| self.is_current(id))
            .unwrap_or_else(|| Id {
                owner: self.owner.clone(),
                identity: Arc::default(),
            }))
    }

    pub async fn close(
        &mut self,
        _id: Id,
    ) -> Result<()> {
        Ok(())
    }

    pub async fn shutdown(self) -> Result<()> {
        Ok(())
    }
}
