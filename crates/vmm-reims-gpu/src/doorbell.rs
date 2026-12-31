use super::{DoorbellSite, Host, Layout, bars::Bars, error, lock};
use std::collections::BTreeMap;
use vmm_contracts::{DoorbellMatch, DoorbellToken, Gpa, NotifierHandle, VmmError};

struct Route {
    site: DoorbellSite,
    ring: u32,
    handle: NotifierHandle,
    token: Option<DoorbellToken>,
}

impl DoorbellSite {
    fn bar(self) -> u8 {
        match self {
            Self::Register => 0,
            Self::Page(_) => 4,
        }
    }
    fn descriptor(self, base: Gpa, ring: u32) -> DoorbellMatch {
        let offset = match self {
            Self::Register => Layout::BAR0_REG_DOORBELL,
            Self::Page(page) => u64::from(page) * Layout::BAR4_DOORBELL_PAGE_SIZE,
        };
        DoorbellMatch {
            gpa: Gpa(base.0 + offset),
            length: 4,
            match_value: Some(ring.into()),
        }
    }
}

#[derive(Default)]
pub(super) struct Bells {
    suspended: bool,
    pub restoring: bool,
    control: Option<DoorbellToken>,
    routes: BTreeMap<u64, Route>,
}

fn unregister(host: &Host, token: &mut Option<DoorbellToken>) -> Result<(), VmmError> {
    if let Some(t) = *token {
        host.hv.unregister_doorbell(t)?;
        *token = None;
    }
    Ok(())
}

impl Bells {
    pub fn unbind(&mut self, host: &Host, bar: u8) -> Result<(), VmmError> {
        let mut result = Ok(());
        if bar == 0 {
            result = unregister(host, &mut self.control);
        }
        for route in self.routes.values_mut().filter(|r| r.site.bar() == bar) {
            result = result.and(unregister(host, &mut route.token));
        }
        result
    }

    pub fn bind(&mut self, host: &Host, bar: u8, base: Gpa) -> Result<(), VmmError> {
        if self.suspended {
            return Ok(());
        }
        if bar == 0
            && self.control.is_none()
            && let Some(handle) = host.control
        {
            self.control = host.hv.register_doorbell(
                DoorbellSite::Register.descriptor(base, Layout::DOORBELL_CONTROL_VALUE),
                handle,
            )?;
        }
        for route in self
            .routes
            .values_mut()
            .filter(|r| r.site.bar() == bar && r.token.is_none())
        {
            route.token = host
                .hv
                .register_doorbell(route.site.descriptor(base, route.ring), route.handle)?;
        }
        Ok(())
    }

    fn remove(&mut self, host: &Host, id: u64) -> Result<(), VmmError> {
        if let Some(r) = self.routes.get_mut(&id) {
            unregister(host, &mut r.token)?;
            self.routes.remove(&id);
        }
        Ok(())
    }

    fn stage_route(
        &self,
        staged: &mut Self,
        id: u64,
        site: DoorbellSite,
        ring: u32,
        handle: Option<NotifierHandle>,
    ) -> bool {
        // The adapter drops its old duplicate on a successful revoke or
        // replacement by ID or by match. Keep rollback handles usable.
        if self.routes.contains_key(&id) {
            return false;
        }
        let Some(handle) = handle else {
            return staged.routes.remove(&id).is_some();
        };
        let same_match = |r: &Route| r.site == site && r.ring == ring;
        if ring == Layout::DOORBELL_CONTROL_VALUE || self.routes.values().any(same_match) {
            return false;
        }
        let routes = &mut staged.routes;
        routes.retain(|_, r| !same_match(r));
        if routes.len() >= Layout::MAX_DOORBELL_ROUTES as usize && !routes.contains_key(&id) {
            return false;
        }
        routes.insert(
            id,
            Route {
                site,
                ring,
                handle,
                token: None,
            },
        );
        true
    }

    pub fn replace_routes(&mut self, staged: Self) {
        // Quiesce already unregistered every old token.
        self.routes = staged.routes;
    }

    pub fn clear(&mut self, host: &Host) -> Result<(), VmmError> {
        self.unbind(host, 0).and(self.unbind(host, 4))?;
        self.routes.clear();
        Ok(())
    }
}

impl Bars {
    pub fn suspended(&self) -> bool {
        self.bells.suspended
    }

    pub fn suspend(&mut self, host: &Host) -> Result<(), VmmError> {
        self.bells.suspended = true;
        self.bells.unbind(host, 0).and(self.bells.unbind(host, 4))
    }

    pub fn resume(&mut self, host: &Host) -> Result<(), VmmError> {
        self.bells.suspended = false;
        for bar in [0, 4] {
            if let Some(base) = self.base(bar)
                && let Err(e) = self.bells.bind(host, bar, base)
            {
                self.suspend(host)
                    .map_err(|undo| error(format!("{e}, suspend: {undo}")))?;
                return Err(e);
            }
        }
        Ok(())
    }

    pub fn route(
        &mut self,
        host: &Host,
        id: u64,
        site: DoorbellSite,
        ring: u32,
        handle: Option<NotifierHandle>,
    ) -> Result<bool, VmmError> {
        if host.closed() || !host.config.enable_route_doorbell {
            return Ok(false);
        }
        if self.bells.restoring {
            let mut restore = lock(&host.restore)?;
            let Some(stage) = restore.as_mut().filter(|s| s.local()) else {
                return Ok(false);
            };
            return Ok(self
                .bells
                .stage_route(&mut stage.bells, id, site, ring, handle));
        }
        if self.bells.suspended && handle.is_some() {
            return Ok(false);
        }
        self.bells.remove(host, id)?;
        let Some(handle) = handle else {
            return Ok(true);
        };
        if ring == Layout::DOORBELL_CONTROL_VALUE {
            return Ok(false);
        }
        if let Some((&old, _)) = self
            .bells
            .routes
            .iter()
            .find(|(_, r)| r.site == site && r.ring == ring)
        {
            self.bells.remove(host, old)?;
        }
        if self.bells.routes.len() >= Layout::MAX_DOORBELL_ROUTES as usize {
            return Ok(false);
        }
        let Some(base) = self.base(site.bar()) else {
            return Ok(false);
        };
        let desc = site.descriptor(base, ring);
        let Some(token) = host.hv.register_doorbell(desc, handle)? else {
            return Ok(false);
        };
        self.bells.routes.insert(
            id,
            Route {
                site,
                ring,
                handle,
                token: Some(token),
            },
        );
        Ok(true)
    }
}
