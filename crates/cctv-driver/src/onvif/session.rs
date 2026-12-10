//! The ONVIF session: one device, one HTTP client, one device-service URL.
//!
//! This is where the builders in [`super::device`], [`super::media`] and
//! [`super::ptz`] meet the wire.  Each call wraps its body in
//! [`super::soap::envelope`] with a WS-Security header and POSTs it through
//! `cctv-transport`'s shared client, which already negotiates HTTP Digest / Basic
//! for the devices that want that *in addition to* WS-Security.
//!
//! Service endpoints come from `GetCapabilities` and are cached after the first
//! call: a device answers `XAddr`s that differ from its device-service URL, and
//! every later call has to address the right one.

use std::sync::Mutex;

use cctv_transport::http::{HttpClient, HttpConfig, Method};
use cctv_transport::xml;

use super::device::{
    build_get_capabilities, build_get_device_information, parse_capabilities,
    parse_device_information, DeviceInformation, Services,
};
use super::error::OnvifError;
use super::events;
use super::media::{
    build_get_profiles, build_get_snapshot_uri, build_get_stream_uri, parse_media_uri,
    parse_profiles, MediaProfile,
};
use super::ptz::{
    build_absolute_move, build_continuous_move, build_get_presets, build_goto_preset,
    build_remove_preset, build_set_preset, build_stop, parse_presets, parse_set_preset,
};
use super::soap::{
    build_get_system_date_time, envelope, fresh_nonce, parse_system_date_time, Credentials,
    SystemDateAndTime,
};

/// The `Content-Type` ONVIF services expect.
const SOAP_CONTENT_TYPE: &str = "application/soap+xml";

/// One ONVIF device.
///
/// Cheap to share: every method takes `&self`, and the only mutable state is the
/// cached service table behind a `Mutex` that is never held across an `await`.
#[derive(Debug)]
pub struct OnvifSession {
    http: HttpClient,
    credentials: Credentials,
    device_url: String,
    services: Mutex<Option<Services>>,
    device_time: Mutex<Option<SystemDateAndTime>>,
}

impl OnvifSession {
    /// Build a session against a device-service URL (the `XAddr` discovery
    /// reports, or `http://host/onvif/device_service`).
    ///
    /// `config` carries the timeout and whether to accept the self-signed
    /// certificates cameras ship.  Its `username` / `password` are ignored:
    /// ONVIF authenticates at the message level ([`Credentials`]), and passing
    /// them to the HTTP client too would answer a 401 challenge the device did
    /// not ask for.
    pub fn new(
        device_url: impl Into<String>,
        credentials: Credentials,
        config: HttpConfig,
    ) -> Result<Self, OnvifError> {
        let config = HttpConfig {
            username: None,
            password: None,
            ..config
        };
        Ok(Self {
            http: HttpClient::new(config)?,
            credentials,
            device_url: device_url.into(),
            services: Mutex::new(None),
            device_time: Mutex::new(None),
        })
    }

    /// The device-service URL this session was built against.
    pub fn device_url(&self) -> &str {
        &self.device_url
    }

    /// POST one SOAP body to `url` and return the reply text.
    ///
    /// A SOAP fault becomes [`OnvifError::Fault`] with its reason, and a
    /// non-success status with no fault becomes [`OnvifError::Status`] — a caller
    /// never has to look at a status code or a fault document itself.
    async fn post(
        &self,
        url: &str,
        body: &str,
        header: Option<&str>,
    ) -> Result<String, OnvifError> {
        let request = envelope(header, body);
        let response = self
            .http
            .request(
                Method::Post,
                url,
                Some(SOAP_CONTENT_TYPE),
                Some(request.into_bytes()),
            )
            .await?;
        let text = response.text();
        if let Some(reason) = xml::soap_fault(&text) {
            return Err(OnvifError::Fault(reason));
        }
        if !response.is_success() {
            return Err(OnvifError::Status(response.status));
        }
        Ok(text)
    }

    async fn call(&self, url: &str, body: &str) -> Result<String, OnvifError> {
        let header = self.auth_header().await?;
        self.post(url, body, Some(&header)).await
    }

    /// Build a WS-Security header using the cached device clock, fetching it
    /// (PRE_AUTH) on first use.  Falls back to the local clock when the device
    /// cannot report time; the caller never fails a request solely because of
    /// clock discovery.
    async fn auth_header(&self) -> Result<String, OnvifError> {
        let cached = self.device_time.lock().ok().and_then(|g| g.clone());
        let dt = match cached {
            Some(d) => d,
            None => match self.system_date_time().await {
                Ok(d) => {
                    if let Ok(mut g) = self.device_time.lock() {
                        *g = Some(d.clone());
                    }
                    d
                }
                Err(_) => return Ok(self.credentials.header()),
            },
        };
        match dt.utc_datetime() {
            Some(created) => Ok(self.credentials.header_with(&fresh_nonce(), created)),
            None => Ok(self.credentials.header()),
        }
    }

    /// `GetSystemDateAndTime` (PRE_AUTH) and parse the device date/time.
    ///
    /// This is unauthenticated by ONVIF spec, so it must not carry a WS-Security
    /// header; it is the clock source for [`Credentials`] skew repair.
    pub async fn system_date_time(&self) -> Result<SystemDateAndTime, OnvifError> {
        let reply = self
            .post(&self.device_url, &build_get_system_date_time(), None)
            .await?;
        parse_system_date_time(&reply)
    }

    /// `GetDeviceInformation` against the device service.
    pub async fn device_information(&self) -> Result<DeviceInformation, OnvifError> {
        let reply = self
            .call(&self.device_url, build_get_device_information())
            .await?;
        parse_device_information(&reply)
    }

    /// `GetCapabilities`, cached: the Media and PTZ `XAddr`s.
    pub async fn services(&self) -> Result<Services, OnvifError> {
        if let Some(cached) = self.services.lock().ok().and_then(|guard| guard.clone()) {
            return Ok(cached);
        }
        let reply = self
            .call(&self.device_url, build_get_capabilities())
            .await?;
        let services = parse_capabilities(&reply)?;
        if let Ok(mut guard) = self.services.lock() {
            *guard = Some(services.clone());
        }
        Ok(services)
    }

    /// The Media service URL, or [`OnvifError::MissingService`].
    async fn media_url(&self) -> Result<String, OnvifError> {
        self.services()
            .await?
            .media
            .ok_or(OnvifError::MissingService("Media"))
    }

    /// The PTZ service URL, or [`OnvifError::MissingService`].
    async fn ptz_url(&self) -> Result<String, OnvifError> {
        self.services()
            .await?
            .ptz
            .ok_or(OnvifError::MissingService("PTZ"))
    }

    /// The Events service URL, or [`OnvifError::MissingService`].
    pub async fn events_url(&self) -> Result<String, OnvifError> {
        self.services()
            .await?
            .events
            .ok_or(OnvifError::MissingService("Events"))
    }

    /// The Search service URL (Profile G), or [`OnvifError::MissingService`].
    pub async fn search_url(&self) -> Result<String, OnvifError> {
        self.services()
            .await?
            .search
            .ok_or(OnvifError::MissingService("Search"))
    }

    /// The Playback service URL (Profile G), or [`OnvifError::MissingService`].
    pub async fn playback_url(&self) -> Result<String, OnvifError> {
        self.services()
            .await?
            .playback
            .ok_or(OnvifError::MissingService("Playback"))
    }

    /// `GetRecordingSummary` against the Search service (Profile G).
    pub async fn get_recording_summary(
        &self,
    ) -> Result<super::profile_g::RecordingSummary, OnvifError> {
        let search_url = self.search_url().await?;
        let body = super::profile_g::build_get_recording_summary();
        let reply = self.call(&search_url, &body).await?;
        super::profile_g::parse_get_recording_summary(&reply)
    }

    /// `FindRecordings` against the Search service (Profile G).
    pub async fn find_recordings(
        &self,
        scope_token: Option<&str>,
        earliest: Option<&str>,
        latest: Option<&str>,
        max_matches: u32,
    ) -> Result<String, OnvifError> {
        let search_url = self.search_url().await?;
        let body =
            super::profile_g::build_find_recordings(scope_token, earliest, latest, max_matches);
        let reply = self.call(&search_url, &body).await?;
        super::profile_g::parse_find_recordings(&reply)
    }

    /// `GetRecordingSearchResults` against the Search service (Profile G).
    pub async fn get_recording_search_results(
        &self,
        search_token: &str,
        max_results: u32,
    ) -> Result<Vec<super::profile_g::RecordingItem>, OnvifError> {
        let search_url = self.search_url().await?;
        let body = super::profile_g::build_get_recording_search_results(search_token, max_results);
        let reply = self.call(&search_url, &body).await?;
        super::profile_g::parse_get_recording_search_results(&reply)
    }

    /// `GetPlaybackUri` against the Playback service (Profile G).
    pub async fn get_playback_uri(
        &self,
        recording_token: &str,
        stream_setup: &str,
    ) -> Result<super::profile_g::PlaybackUri, OnvifError> {
        let playback_url = self.playback_url().await?;
        let body = super::profile_g::build_get_playback_uri(recording_token, stream_setup);
        let reply = self.call(&playback_url, &body).await?;
        super::profile_g::parse_get_playback_uri(&reply)
    }

    /// `CreatePullPointSubscription` against the events service.
    pub async fn create_pull_point_subscription(
        &self,
        initial_termination_time: Option<std::time::Duration>,
        topic_filter: Option<&str>,
    ) -> Result<events::SubscriptionReference, OnvifError> {
        let events_url = self.events_url().await?;
        let body =
            events::build_create_pull_point_subscription(initial_termination_time, topic_filter);
        let reply = self.call(&events_url, &body).await?;
        events::parse_create_pull_point_subscription(&reply)
    }

    /// `PullMessages` against the subscription's pull-point URL.
    pub async fn pull_messages(
        &self,
        pull_point_url: &str,
        timeout: std::time::Duration,
        message_limit: u32,
    ) -> Result<Vec<events::OnvifEvent>, OnvifError> {
        let body = events::build_pull_messages(timeout, message_limit);
        let reply = self.call(pull_point_url, &body).await?;
        events::parse_pull_messages(&reply)
    }

    /// `Renew` subscription against the subscription's pull-point URL.
    pub async fn renew_subscription(
        &self,
        pull_point_url: &str,
        termination_time: std::time::Duration,
    ) -> Result<events::RenewResponse, OnvifError> {
        let body = events::build_renew(termination_time);
        let reply = self.call(pull_point_url, &body).await?;
        events::parse_renew(&reply)
    }

    /// `Unsubscribe` against the subscription's pull-point URL.
    pub async fn unsubscribe(&self, pull_point_url: &str) -> Result<(), OnvifError> {
        let body = events::build_unsubscribe();
        self.call(pull_point_url, body).await.map(|_| ())
    }

    /// `GetProfiles`.
    pub async fn profiles(&self) -> Result<Vec<MediaProfile>, OnvifError> {
        let reply = self
            .call(&self.media_url().await?, build_get_profiles())
            .await?;
        Ok(parse_profiles(&reply))
    }

    /// `GetStreamUri` for one profile.
    pub async fn stream_uri(&self, profile_token: &str) -> Result<String, OnvifError> {
        let reply = self
            .call(
                &self.media_url().await?,
                &build_get_stream_uri(profile_token),
            )
            .await?;
        parse_media_uri(&reply)
    }

    /// `GetSnapshotUri` for one profile.
    pub async fn snapshot_uri(&self, profile_token: &str) -> Result<String, OnvifError> {
        let reply = self
            .call(
                &self.media_url().await?,
                &build_get_snapshot_uri(profile_token),
            )
            .await?;
        parse_media_uri(&reply)
    }

    /// Fetch a snapshot's bytes from a URI `GetSnapshotUri` returned.
    ///
    /// The image is served by the device's own HTTP server, not by a SOAP
    /// service, so this is a plain `GET`.
    pub async fn snapshot_bytes(&self, uri: &str) -> Result<(Vec<u8>, String), OnvifError> {
        let response = self.http.request(Method::Get, uri, None, None).await?;
        if !response.is_success() {
            return Err(OnvifError::Status(response.status));
        }
        let content_type = response
            .content_type
            .unwrap_or_else(|| "image/jpeg".to_string());
        Ok((response.body, content_type))
    }

    /// `ContinuousMove`.
    pub async fn continuous_move(
        &self,
        profile_token: &str,
        pan: f32,
        tilt: f32,
        zoom: f32,
        timeout_secs: Option<u64>,
    ) -> Result<(), OnvifError> {
        self.call(
            &self.ptz_url().await?,
            &build_continuous_move(profile_token, pan, tilt, zoom, timeout_secs),
        )
        .await
        .map(|_| ())
    }

    /// `AbsoluteMove` in the generic position space.
    pub async fn absolute_move(
        &self,
        profile_token: &str,
        pan: f32,
        tilt: f32,
        zoom: f32,
    ) -> Result<(), OnvifError> {
        self.call(
            &self.ptz_url().await?,
            &build_absolute_move(profile_token, pan, tilt, zoom),
        )
        .await
        .map(|_| ())
    }

    /// `Stop`.
    pub async fn stop(
        &self,
        profile_token: &str,
        pan_tilt: bool,
        zoom: bool,
    ) -> Result<(), OnvifError> {
        self.call(
            &self.ptz_url().await?,
            &build_stop(profile_token, pan_tilt, zoom),
        )
        .await
        .map(|_| ())
    }

    /// `GetPresets`.
    pub async fn presets(&self, profile_token: &str) -> Result<Vec<cctv_core::Preset>, OnvifError> {
        let reply = self
            .call(&self.ptz_url().await?, &build_get_presets(profile_token))
            .await?;
        Ok(parse_presets(&reply))
    }

    /// `SetPreset`: stores the current position, returning the assigned token.
    pub async fn set_preset(
        &self,
        profile_token: &str,
        name: &str,
        preset_token: Option<&str>,
    ) -> Result<String, OnvifError> {
        let reply = self
            .call(
                &self.ptz_url().await?,
                &build_set_preset(profile_token, name, preset_token),
            )
            .await?;
        parse_set_preset(&reply)
            .ok_or_else(|| OnvifError::Parse("SetPresetResponse carried no PresetToken".into()))
    }

    /// `GotoPreset`.
    pub async fn goto_preset(
        &self,
        profile_token: &str,
        preset_token: &str,
    ) -> Result<(), OnvifError> {
        self.call(
            &self.ptz_url().await?,
            &build_goto_preset(profile_token, preset_token),
        )
        .await
        .map(|_| ())
    }

    /// `RemovePreset`.
    pub async fn remove_preset(
        &self,
        profile_token: &str,
        preset_token: &str,
    ) -> Result<(), OnvifError> {
        self.call(
            &self.ptz_url().await?,
            &build_remove_preset(profile_token, preset_token),
        )
        .await
        .map(|_| ())
    }
}

/// The host of a `scheme://host[:port]/...` URL.
///
/// The session already holds its URL, and a probe result wants the address; this
/// is the one place a driver needs to take a URL apart.
pub(crate) fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(bracketed) = host.strip_prefix('[') {
        return bracketed.split_once(']').map(|(v6, _)| v6.to_string());
    }
    let host = host.split(':').next().unwrap_or(host);
    (!host.is_empty()).then(|| host.to_string())
}

#[cfg(test)]
mod tests {
    use super::host_of;

    #[test]
    fn the_host_is_read_from_the_authority_only() {
        assert_eq!(
            host_of("http://192.168.1.64/onvif/device_service").as_deref(),
            Some("192.168.1.64")
        );
        assert_eq!(
            host_of("https://admin:pw@cam.local:8443/onvif").as_deref(),
            Some("cam.local")
        );
        assert_eq!(host_of("http://[fe80::1]:80/x").as_deref(), Some("fe80::1"));
        assert_eq!(host_of("http:///nohost"), None);
    }
}
