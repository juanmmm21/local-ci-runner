//! `GET` condicionales con `ETag` (ADR 0013): cada petición lleva el `ETag` de la última respuesta
//! en `If-None-Match`, y un 304 no gasta cuota de la API. Lo usan el sondeo de repos y el de
//! re-ejecuciones.

use std::collections::HashMap;

use reqwest::header::{ETAG, IF_NONE_MATCH, LINK};
use reqwest::{Method, StatusCode};
use serde::Deserialize;

use crate::app::{check_status, send};
use crate::{AccessToken, GithubApp, GithubError};

/// Última respuesta buena de una URL, para repetirla si GitHub contesta 304.
#[derive(Debug, Clone)]
pub(crate) struct CachedPage {
    pub(crate) etag: String,
    pub(crate) body: Vec<u8>,
    /// El `rel="next"` de su cabecera `Link`, ya como ruta de la API.
    pub(crate) next: Option<String>,
}

pub(crate) struct Fetcher<'a> {
    pub(crate) app: &'a GithubApp,
    pub(crate) token: &'a AccessToken,
    pub(crate) pages: HashMap<String, CachedPage>,
    pub(crate) requests: usize,
    pub(crate) not_modified: usize,
}

pub(crate) enum Fetched {
    Page(CachedPage),
    /// 404 o 422: lo pedido no existe (un SHA que un force push dejó huérfano...).
    Missing,
}

impl Fetcher<'_> {
    pub(crate) async fn json<T: for<'de> Deserialize<'de>>(
        &mut self,
        endpoint: &str,
    ) -> Result<T, GithubError> {
        let page = self.page(endpoint, true).await?;
        match page {
            Fetched::Page(page) => decode(&page.body, endpoint),
            Fetched::Missing => Err(GithubError::Api {
                endpoint: endpoint.to_owned(),
                status: 404,
                message: "Not Found".to_owned(),
            }),
        }
    }

    pub(crate) async fn all_pages<T: for<'de> Deserialize<'de>>(
        &mut self,
        first: &str,
    ) -> Result<Vec<T>, GithubError> {
        let mut items = Vec::new();
        let mut endpoint = Some(first.to_owned());
        while let Some(current) = endpoint {
            let page = match self.page(&current, true).await? {
                Fetched::Page(page) => page,
                Fetched::Missing => {
                    return Err(GithubError::Api {
                        endpoint: current,
                        status: 404,
                        message: "Not Found".to_owned(),
                    });
                }
            };
            items.extend(decode::<Vec<T>>(&page.body, &current)?);
            endpoint = page.next;
        }
        Ok(items)
    }

    /// Un `GET`; con `conditional`, con el `ETag` guardado y guardando el nuevo.
    pub(crate) async fn page(
        &mut self,
        endpoint: &str,
        conditional: bool,
    ) -> Result<Fetched, GithubError> {
        let cached = if conditional {
            self.pages.get(endpoint).cloned()
        } else {
            None
        };
        let mut request = self.app.request(Method::GET, endpoint, self.token.expose());
        if let Some(cached) = &cached {
            request = request.header(IF_NONE_MATCH, &cached.etag);
        }
        self.requests += 1;
        let response = send(request, endpoint).await?;
        let status = response.status();
        if status == StatusCode::NOT_MODIFIED
            && let Some(cached) = cached
        {
            self.not_modified += 1;
            return Ok(Fetched::Page(cached));
        }
        if matches!(
            status,
            StatusCode::NOT_FOUND | StatusCode::UNPROCESSABLE_ENTITY
        ) && !conditional
        {
            return Ok(Fetched::Missing);
        }
        let response = check_status(response, endpoint).await?;
        let etag = header_string(&response, ETAG);
        let next = match header_string(&response, LINK) {
            Some(link) => next_link(&link)
                .map(|url| self.endpoint_of(&url, endpoint))
                .transpose()?,
            None => None,
        };
        let body = response
            .bytes()
            .await
            .map_err(|source| GithubError::Http {
                endpoint: endpoint.to_owned(),
                source,
            })?
            .to_vec();
        let page = CachedPage {
            etag: etag.clone().unwrap_or_default(),
            body,
            next,
        };
        if conditional {
            match etag {
                Some(_) => {
                    self.pages.insert(endpoint.to_owned(), page.clone());
                }
                None => {
                    self.pages.remove(endpoint);
                }
            }
        }
        Ok(Fetched::Page(page))
    }

    /// GitHub pagina con URLs absolutas; se pasan a ruta para reutilizar la autenticación.
    fn endpoint_of(&self, url: &str, endpoint: &str) -> Result<String, GithubError> {
        url.strip_prefix(self.app.api_url())
            .filter(|path| path.starts_with('/'))
            .map(str::to_owned)
            .ok_or_else(|| GithubError::UnexpectedResponse {
                endpoint: endpoint.to_owned(),
                reason: format!("the next page points outside the API: {url}"),
            })
    }
}

fn header_string(
    response: &reqwest::Response,
    name: reqwest::header::HeaderName,
) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// La URL con `rel="next"` de una cabecera `Link`.
fn next_link(link: &str) -> Option<String> {
    link.split(',').find_map(|part| {
        let (url, params) = part.split_once(';')?;
        let is_next = params
            .split(';')
            .any(|param| param.trim() == "rel=\"next\"");
        is_next.then(|| {
            url.trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_owned()
        })
    })
}

pub(crate) fn decode<T: for<'de> Deserialize<'de>>(
    body: &[u8],
    endpoint: &str,
) -> Result<T, GithubError> {
    serde_json::from_slice(body).map_err(|error| GithubError::UnexpectedResponse {
        endpoint: endpoint.to_owned(),
        reason: error.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_next_link_is_found_among_the_others() {
        let link = "<https://api.github.com/repositories/1/pulls?page=2>; rel=\"next\", \
                    <https://api.github.com/repositories/1/pulls?page=5>; rel=\"last\"";
        assert_eq!(
            next_link(link).as_deref(),
            Some("https://api.github.com/repositories/1/pulls?page=2")
        );
        assert_eq!(
            next_link("<https://api.github.com/x?page=1>; rel=\"prev\""),
            None
        );
    }
}
