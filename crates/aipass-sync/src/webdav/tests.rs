use super::*;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;

#[test]
fn list_finds_snapshots_in_encoded_folders_and_keeps_the_successful_etag() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    let prefix = "Team%20%26%20%E5%BC%80%E5%8F%91/100%25";
    let id = crate::snapshot_id(b"encrypted fixture");
    let xml = format!(
        r#"<D:multistatus xmlns:D="DAV:">
      <D:response><D:href>/{prefix}/snapshots/</D:href></D:response>
      <D:response><D:href>http://{addr}/{prefix}/snapshots/{id}.aipsnapshot</D:href>
        <D:propstat><D:prop><D:getetag>&quot;v&#49;&quot;</D:getetag><D:getcontentlength>9</D:getcontentlength></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>
        <D:propstat><D:prop><D:getetag/><D:getcontentlength>0</D:getcontentlength></D:prop><D:status>HTTP/1.1 404 Not Found</D:status></D:propstat>
      </D:response></D:multistatus>"#
    );
    let mock = std::thread::spawn(move || {
        let (mut socket, _) = server.accept().unwrap();
        let mut reader = BufReader::new(&socket);
        let mut request = String::new();
        reader.read_line(&mut request).unwrap();
        assert_eq!(
            request.trim(),
            format!("PROPFIND /{prefix}/snapshots HTTP/1.1")
        );
        let mut headers = String::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
            headers.push_str(&line);
        }
        let size: usize = headers
            .lines()
            .find_map(|h| {
                h.to_ascii_lowercase()
                    .strip_prefix("content-length: ")
                    .and_then(|v| v.parse().ok())
            })
            .unwrap();
        std::io::Read::read_exact(&mut reader, &mut vec![0; size]).unwrap();
        write!(socket, "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{xml}", xml.len()).unwrap();
    });
    let dav = HttpWebDavClient::new(&format!("http://{addr}/{prefix}"), None, None).unwrap();
    let entries = dav.list("snapshots").unwrap();
    mock.join().unwrap();
    assert_eq!(
        entries,
        vec![WebDavEntry {
            path: format!("snapshots/{id}.aipsnapshot"),
            etag: Some("\"v1\"".into()),
            len: 9
        }]
    );
}

#[test]
fn property_authentication_and_server_errors_abort_the_listing() {
    for (status, kind) in [
        ("401 Unauthorized", WebDavErrorKind::AuthFailed),
        ("403 Forbidden", WebDavErrorKind::AuthFailed),
        ("503 Service Unavailable", WebDavErrorKind::ServerError),
    ] {
        let xml = format!(
            r#"<multistatus xmlns="DAV:"><response><href>/objects/a.aipobj</href>
          <propstat><prop><getcontentlength>40</getcontentlength></prop><status>HTTP/1.1 200 OK</status></propstat>
          <propstat><prop><getetag/></prop><status>HTTP/1.1 {status}</status></propstat>
        </response></multistatus>"#
        );
        let error = parse_propfind_response(&xml, "objects").unwrap_err();
        assert_eq!(error.downcast_ref::<WebDavError>().unwrap().kind(), kind);
    }
}

#[test]
fn incomplete_or_non_dav_listings_are_not_empty_vaults() {
    for xml in [
        "",
        "<html><body>Sign in</body></html>",
        "<D:multistatus xmlns:D=\"DAV:\"><D:response>",
    ] {
        assert!(parse_propfind_response(xml, "snapshots").is_err(), "{xml}");
    }
    assert!(
        parse_propfind_response("<D:multistatus xmlns:D=\"DAV:\"/>", "snapshots")
            .unwrap()
            .is_empty()
    );
}
