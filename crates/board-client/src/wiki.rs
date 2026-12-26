use board_core::{
    BoardId, Page, WikiPath,
    id::WikiPageId,
    wiki::{WikiPage, WikiPageHead},
};
use board_protocol::{
    HEADER_X_BOARD_IDEMPOTENCY_KEY, feature,
    wiki::{self, WikiListQuery, WikiWriteResult},
};
use serde::de::DeserializeOwned;

use super::{
    Bytes, Client, ClientError, HttpMethod, Instant, OutgoingRequest, connect_until,
    encode_query_component, full_body, io, percent_encode_header_component, post, read_capped,
    request_until, rpc_result, unix_connection,
};

/// The page and revision addressed by a wiki write.
#[derive(Debug)]
pub enum WikiWriteTarget<'a> {
    /// Create a page at an unused path.
    Create(&'a WikiPath),
    /// Replace the page content at the expected revision.
    Replace(WikiPageId, u64),
    /// Append Markdown at the expected revision.
    Append(WikiPageId, u64),
}

impl Client {
    /// Lists one page of wiki metadata.
    pub async fn list_wiki(&self, query: WikiListQuery) -> Result<Page<WikiPageHead>, ClientError> {
        let mut path = format!("{}?board={}", wiki::PATH_WIKI_PAGES, query.board);
        if let Some(limit) = query.limit {
            path.push_str("&limit=");
            path.push_str(&limit.to_string());
        }
        if let Some(after) = query.after {
            path.push_str("&after=");
            path.push_str(&encode_query_component(&after.0));
        }
        self.wiki_request("wiki.list", HttpMethod::GET, &path, &[], None)
            .await
    }

    /// Reads a page by vault-relative path.
    pub async fn read_wiki(
        &self,
        board: BoardId,
        path: &WikiPath,
    ) -> Result<WikiPage, ClientError> {
        let headers = [
            (wiki::HEADER_BOARD.to_owned(), board.to_string()),
            (
                wiki::HEADER_PATH.to_owned(),
                percent_encode_header_component(path.as_str()),
            ),
        ];
        self.wiki_request(
            "wiki.read",
            HttpMethod::POST,
            wiki::PATH_WIKI_READ,
            &headers,
            None,
        )
        .await
    }

    /// Sends raw Markdown and the client's optional idempotency key.
    pub async fn write_wiki(
        &self,
        board: BoardId,
        target: WikiWriteTarget<'_>,
        markdown: String,
    ) -> Result<WikiWriteResult, ClientError> {
        self.check_session_write("wiki_write", true)?;
        let (method, operation) = match target {
            WikiWriteTarget::Create(_) => ("wiki.create", "create"),
            WikiWriteTarget::Replace(..) => ("wiki.update", "replace"),
            WikiWriteTarget::Append(..) => ("wiki.append", "append"),
        };
        let mut headers = vec![
            (wiki::HEADER_BOARD.to_owned(), board.to_string()),
            (wiki::HEADER_OPERATION.to_owned(), operation.to_owned()),
        ];
        match target {
            WikiWriteTarget::Create(path) => headers.push((
                wiki::HEADER_PATH.to_owned(),
                percent_encode_header_component(path.as_str()),
            )),
            WikiWriteTarget::Replace(page, revision) | WikiWriteTarget::Append(page, revision) => {
                headers.push((wiki::HEADER_PAGE.to_owned(), page.to_string()));
                headers.push((
                    wiki::HEADER_EXPECTED_REVISION.to_owned(),
                    revision.to_string(),
                ));
            }
        }
        if let Some(key) = &self.options.idempotency_key {
            self.require_wiki_feature(feature::IDEMPOTENCY)?;
            headers.push((HEADER_X_BOARD_IDEMPOTENCY_KEY.to_owned(), key.to_string()));
        }
        self.wiki_request(
            method,
            HttpMethod::POST,
            wiki::PATH_WIKI_WRITE,
            &headers,
            Some(markdown),
        )
        .await
    }

    fn require_wiki_feature(&self, feature: &str) -> Result<(), ClientError> {
        if self.welcome.manifest.has_feature(feature) {
            Ok(())
        } else {
            Err(ClientError::Unsupported(format!(
                "daemon does not support the `{feature}` feature"
            )))
        }
    }

    async fn wiki_request<T: DeserializeOwned>(
        &self,
        method: &'static str,
        http_method: HttpMethod,
        path: &str,
        headers: &[(String, String)],
        markdown: Option<String>,
    ) -> Result<T, ClientError> {
        let write = markdown.is_some();
        self.require_wiki_feature(if write {
            feature::WIKI_WRITE
        } else {
            feature::WIKI_READ
        })?;
        let max = if path == wiki::PATH_WIKI_READ {
            self.options
                .max_response_bytes
                .min(wiki::MAX_READ_RESPONSE_BYTES)
        } else {
            self.options.max_response_bytes
        };
        let deadline = Instant::now() + self.options.request_timeout;
        let mut connection =
            connect_until(deadline, method, unix_connection(&self.daemon.socket)).await?;
        let request = self.http_request(
            OutgoingRequest {
                method: http_method,
                path_and_query: path,
                include_protocol: true,
                content_type: write.then_some(wiki::CONTENT_TYPE),
                accept: Some("application/json"),
                last_event_id: None,
            },
            full_body(markdown.map_or_else(Bytes::new, Bytes::from)),
            headers,
            format!("http://localhost{path}"),
            "localhost".to_owned(),
        )?;
        request_until(&self.options, method, deadline, async {
            let response = post(&mut connection, request, method).await?;
            self.options.unread.capture(response.headers());
            let status = response.status();
            let invalid_reply = || ClientError::Protocol("invalid wiki response".to_owned());
            let result = read_capped(response.into_body(), max)
                .await
                .and_then(|bytes| {
                    let value = rpc_result(status, &bytes).map_err(|error| match error {
                        ClientError::Protocol(_) => invalid_reply(),
                        error => error,
                    })?;
                    serde_json::from_value(value).map_err(|_| invalid_reply())
                });
            // A write may have committed before the reply was lost or became unreadable.
            result.map_err(|error| match error {
                ClientError::Io(_) | ClientError::Protocol(_) if write => {
                    ClientError::ResponseLost {
                        method,
                        retryable: true,
                        source: io::Error::other("could not read the wiki write response"),
                    }
                }
                error => error,
            })
        })
        .await
        .map_err(|error| error.with_retryable(!write || self.options.idempotency_key.is_some()))
    }
}
