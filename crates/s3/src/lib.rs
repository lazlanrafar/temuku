//! One object of an S3 bucket such as Cloudflare R2: written, read or looked at, signed with AWS Signature Version 4. A file
//! streams from the disk and goes up in one PUT, which S3 takes up to 5 GB; backups stay below 2. The object is never
//! replaced: `If-None-Match: *` makes the bucket refuse a name that is taken.
use aws_lc_rs::{digest, hmac};
use data_encoding::HEXLOWER;
use std::{
    fmt,
    io::{self, Read, Write},
    time::{SystemTime, UNIX_EPOCH},
};
use temuku_link::{answer, Answer, Stream};
use temuku_proto::{
    cron::ymd,
    deploy::{check, Bucket},
};
use zeroize::Zeroizing;

/// SHA-256 of nothing, the body of a GET or a HEAD.
const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Opens the connection to a host: `temuku_link::https`, or a plain one in a test.
pub type Connect<'a> = &'a dyn Fn(&str) -> io::Result<Box<dyn Stream>>;

#[derive(Debug, PartialEq)]
pub enum Error {
    /// An object of that name is there already, and it stays as it is.
    Taken,
    /// The status and the code of S3, such as `NoSuchBucket`. Its own words are not passed on.
    Refused(u16, String),
    /// Nobody knows whether it arrived.
    Broke(String),
}

/// Plain English that says what to do, without a key.
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::Taken => write!(f, "The bucket already holds a file of that name, and it is never replaced. The next backup gets another name."),
            Error::Broke(why) => write!(f, "{why}"),
            Error::Refused(status, code) => match (code.as_str(), status) {
                ("RequestTimeTooSkewed", _) => write!(f, "The bucket refused it because the clock of this server is wrong. Set its time, for example with NTP."),
                ("NoSuchBucket", _) | (_, 404) => write!(f, "There is no bucket of that name at this endpoint. Check both."),
                ("AuthorizationHeaderMalformed" | "PermanentRedirect" | "InvalidRegionName", _) | (_, 301 | 307) => write!(f, "The bucket is in another region. Check the region and the endpoint; Cloudflare R2 takes auto."),
                (_, 401 | 403) => write!(f, "The bucket does not accept these keys, or they may not write to it (HTTP {status}). Make a token that may read and write the objects of this bucket."),
                ("", _) => write!(f, "The bucket answered with HTTP {status}."),
                _ => write!(f, "The bucket answered with HTTP {status} ({code})."),
            },
        }
    }
}

/// Writes `size` bytes of `body` as `PREFIX/ASSET`. `sha256` is the hex SHA-256 of them: the bucket refuses anything else.
pub fn put(connect: Connect, b: &Bucket, asset: &str, body: &mut dyn Read, size: u64, sha256: &str) -> Result<(), Error> {
    let extra = format!("Content-Type: application/octet-stream\r\nContent-Length: {size}\r\nIf-None-Match: *\r\n");
    let (status, _, _, answer) = send(connect, b, "PUT", asset, sha256, &extra, Some((body, size)))?;
    match status {
        200 | 201 => Ok(()),
        412 => Err(Error::Taken),
        _ => {
            let refused = Error::Refused(status, code(answer));
            // A locked object, where the bucket does not know If-None-Match.
            let locked = matches!(status, 403 | 409) && matches!(head(connect, b, asset), Ok(Some(_)));
            Err(if locked { Error::Taken } else { refused })
        }
    }
}

/// The size of an object, or None when there is none.
pub fn head(connect: Connect, b: &Bucket, asset: &str) -> Result<Option<u64>, Error> {
    match send(connect, b, "HEAD", asset, EMPTY, "", None)? {
        (200, _, size, _) => Ok(Some(size.unwrap_or_default())),
        (404, ..) => Ok(None),
        (status, ..) => Err(Error::Refused(status, String::new())),
    }
}

/// The content of an object as it comes, and its size when the bucket says it.
pub fn get(connect: Connect, b: &Bucket, asset: &str) -> Result<(Box<dyn Read>, Option<u64>), Error> {
    match send(connect, b, "GET", asset, EMPTY, "", None)? {
        (200, _, size, body) => Ok((body, size)),
        (status, _, _, body) => Err(Error::Refused(status, code(body))),
    }
}

/// One signed request on a connection of its own. `extra`: whole header lines that are not signed.
fn send(connect: Connect, b: &Bucket, method: &str, asset: &str, sha256: &str, extra: &str, body: Option<(&mut dyn Read, u64)>) -> Result<Answer, Error> {
    // Nothing in a path or a header has to be escaped after this.
    let Some(host) = check::bucket(b).then(|| check::endpoint(&b.endpoint)).flatten().filter(|_| check::object(asset)) else {
        return Err(Error::Broke("The settings of the bucket or the name of the file are not allowed.".into()));
    };
    let broke = |e: io::Error| format!("The connection to the bucket at {host} broke off ({e}).");
    let lost = |e| Error::Broke(broke(e));
    let path = format!("/{}/{}/{asset}", b.name, b.prefix);
    let date = stamp(SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64));
    let authorization = authorize(b, method, &path, "", &[("host", host), ("x-amz-content-sha256", sha256), ("x-amz-date", &date)], sha256);
    let request = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nx-amz-content-sha256: {sha256}\r\nx-amz-date: {date}\r\nAuthorization: {authorization}\r\nUser-Agent: temuku\r\n{extra}Connection: close\r\n\r\n");
    let mut s = connect(host).map_err(|e| Error::Broke(format!("The bucket at {host} could not be reached ({e}).")))?;
    s.write_all(request.as_bytes()).map_err(lost)?;
    let (copied, size) = body.map_or((Ok(0), 0), |(body, size)| (io::copy(&mut body.take(size), &mut s), size));
    if copied.as_ref().is_ok_and(|n| *n < size) {
        return Err(Error::Broke(format!("The file {asset} ended early, so it was not sent.")));
    }
    let sent = copied.and_then(|_| s.flush());
    // A bucket that refuses may answer and hang up before it took the whole body: then its answer says why.
    let (status, location, size, body) = answer(s, host, &broke).map_err(|why| Error::Broke(sent.as_ref().err().map_or(why, |e| broke(io::Error::new(e.kind(), e.to_string())))))?;
    match sent {
        Err(e) if status < 400 => Err(lost(e)),
        // The answer to a HEAD has no body, whatever length it says.
        _ if method == "HEAD" => Ok((status, location, size, Box::new(io::empty()))),
        _ => Ok((status, location, size, body)),
    }
}

/// What S3 calls an error: `<Code>NoSuchBucket</Code>`, letters and digits only.
fn code(body: Box<dyn Read>) -> String {
    let mut text = vec![];
    let _ = body.take(8 << 10).read_to_end(&mut text);
    let text = String::from_utf8_lossy(&text);
    let code = text.split_once("<Code>").and_then(|(_, rest)| rest.split_once("</Code>")).map_or("", |(code, _)| code);
    code.chars().filter(char::is_ascii_alphanumeric).take(64).collect()
}

/// `20130524T000000Z`.
fn stamp(at: i64) -> String {
    let ((y, m, d), s) = (ymd(at.div_euclid(86_400)), at.rem_euclid(86_400));
    format!("{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z", s / 3600, s % 3600 / 60, s % 60)
}

/// The Authorization header of AWS Signature Version 4. `headers` in lower case, sorted, with `x-amz-date`; `path` and
/// `query` as they are sent.
fn authorize(b: &Bucket, method: &str, path: &str, query: &str, headers: &[(&str, &str)], sha256: &str) -> String {
    let date = headers.iter().find(|(k, _)| *k == "x-amz-date").map_or("", |(_, v)| v);
    let lines: String = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let signed = headers.iter().map(|(k, _)| *k).collect::<Vec<_>>().join(";");
    let canonical = format!("{method}\n{path}\n{query}\n{lines}\n{signed}\n{sha256}");
    let scope = format!("{}/{}/s3/aws4_request", &date[..8.min(date.len())], b.region);
    let text = format!("AWS4-HMAC-SHA256\n{date}\n{scope}\n{}", HEXLOWER.encode(digest::digest(&digest::SHA256, canonical.as_bytes()).as_ref()));
    let mac = |key: &[u8], text: &str| Zeroizing::new(hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), text.as_bytes()).as_ref().to_vec());
    let secret = Zeroizing::new(format!("AWS4{}", b.secret_key));
    let key = scope.split('/').fold(Zeroizing::new(secret.as_bytes().to_vec()), |key, part| mac(&key, part));
    format!("AWS4-HMAC-SHA256 Credential={}/{scope},SignedHeaders={signed},Signature={}", b.access_key, HEXLOWER.encode(&mac(&key, &text)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        net::{TcpListener, TcpStream},
        sync::mpsc,
        thread,
    };

    /// The keys, the bucket and the time of the examples that AWS publishes.
    fn aws() -> Bucket {
        Bucket {
            endpoint: "https://s3.amazonaws.com".into(),
            region: "us-east-1".into(),
            name: "examplebucket".into(),
            access_key: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            prefix: "backup/abcd1234/shop/2026-12-30".into(),
        }
    }

    /// <https://docs.aws.amazon.com/AmazonS3/latest/API/sig-v4-header-based-auth.html>: GET Object, PUT Object, GET Bucket
    /// Lifecycle and GET Bucket (List Objects).
    #[test]
    fn signs_like_the_examples_of_aws() {
        let (host, date) = (("host", "examplebucket.s3.amazonaws.com"), ("x-amz-date", "20130524T000000Z"));
        let empty = ("x-amz-content-sha256", EMPTY);
        let put = "44ce7dd67c959e0d3524ffac1771dfbba87d2b6b4b4e99e42034a8b803f8b072";
        assert_eq!(HEXLOWER.encode(digest::digest(&digest::SHA256, b"Welcome to Amazon S3.").as_ref()), put);
        let sign = |method: &str, path: &str, query: &str, headers: &[(&str, &str)], sha256: &str| authorize(&aws(), method, path, query, headers, sha256);
        assert_eq!(
            sign("GET", "/test.txt", "", &[host, ("range", "bytes=0-9"), empty, date], EMPTY),
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request,SignedHeaders=host;range;x-amz-content-sha256;x-amz-date,Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
        let headers = [("date", "Fri, 24 May 2013 00:00:00 GMT"), host, ("x-amz-content-sha256", put), date, ("x-amz-storage-class", "REDUCED_REDUNDANCY")];
        assert!(sign("PUT", "/test%24file.text", "", &headers, put).ends_with("Signature=98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"));
        assert!(sign("GET", "/", "lifecycle=", &[host, empty, date], EMPTY).ends_with("Signature=fea454ca298b7da1c68078a5d1bdbfbbe0d65c699e0f91ac7a200a0136783543"));
        assert!(sign("GET", "/", "max-keys=2&prefix=J", &[host, empty, date], EMPTY).ends_with("Signature=34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"));
        assert_eq!((stamp(1_369_353_600), stamp(1_440_938_160)), ("20130524T000000Z".into(), "20150830T123600Z".into()));
    }

    type Asked = mpsc::Receiver<(String, Vec<u8>)>;

    /// Answers each request with the next of `answers` and gives back what was asked: the head and the body.
    fn bucket(answers: Vec<&'static str>) -> (impl Fn(&str) -> io::Result<Box<dyn Stream>>, Asked) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let (to, asked) = (listener.local_addr().unwrap(), mpsc::channel());
        thread::spawn(move || {
            for answer in answers {
                let mut s = listener.accept().unwrap().0;
                let mut from = BufReader::new(s.try_clone().unwrap());
                let mut head = String::new();
                while !head.ends_with("\r\n\r\n") {
                    from.read_line(&mut head).unwrap();
                }
                let length = head.lines().find_map(|l| l.strip_prefix("Content-Length: ")).map_or(0, |n| n.parse().unwrap());
                let mut body = vec![0; length];
                from.read_exact(&mut body).unwrap();
                asked.0.send((head, body)).unwrap();
                s.write_all(format!("HTTP/1.1 {answer}").as_bytes()).unwrap();
            }
        });
        (move |_: &str| Ok(Box::new(TcpStream::connect(to)?) as Box<dyn Stream>), asked.1)
    }

    fn sent(answers: Vec<&'static str>) -> Result<(), Error> {
        let (connect, _asked) = bucket(answers);
        put(&connect, &aws(), "shop.dump.age", &mut &b"file"[..], 4, EMPTY)
    }

    #[test]
    fn puts_gets_and_looks_without_replacing_anything() {
        let (connect, asked) = bucket(vec!["200 OK\r\nContent-Length: 0\r\n\r\n", "200 OK\r\nContent-Length: 7\r\n\r\n", "200 OK\r\nContent-Length: 7\r\n\r\ncontent", "404 Not Found\r\n\r\n"]);
        let b = aws();
        let sha256 = HEXLOWER.encode(digest::digest(&digest::SHA256, b"content").as_ref());
        put(&connect, &b, "shop.dump.age", &mut &b"content"[..], 7, &sha256).unwrap();
        let (head_, body) = asked.recv().unwrap();
        assert!(head_.starts_with("PUT /examplebucket/backup/abcd1234/shop/2026-12-30/shop.dump.age HTTP/1.1\r\nHost: s3.amazonaws.com\r\n") && head_.contains("\r\nIf-None-Match: *\r\n"), "{head_}");
        assert!(head_.contains(&format!("\r\nx-amz-content-sha256: {sha256}\r\n")) && !head_.contains("bPxRfiCYEXAMPLEKEY"));
        assert_eq!(body, b"content");
        assert_eq!(head(&connect, &b, "shop.dump.age"), Ok(Some(7)));
        let mut text = String::new();
        get(&connect, &b, "shop.dump.age").unwrap().0.read_to_string(&mut text).unwrap();
        assert_eq!(text, "content");
        assert_eq!(head(&connect, &b, "gone"), Ok(None));
        // A name that would leave the prefix or break the request asks nothing.
        for bad in ["../x", "a b", "a\r\nX: y", "", "a?x"] {
            assert!(matches!(head(&connect, &b, bad), Err(Error::Broke(_))), "{bad}");
        }
    }

    #[test]
    fn says_why_a_bucket_refuses() {
        assert_eq!(sent(vec!["412 Precondition Failed\r\n\r\n"]), Err(Error::Taken));
        assert_eq!(sent(vec!["403 Forbidden\r\n\r\n<Error><Code>AccessDenied</Code></Error>", "200 OK\r\nContent-Length: 9\r\n\r\n"]), Err(Error::Taken), "locked");
        assert_eq!(sent(vec!["403 Forbidden\r\n\r\n<Error><Code>AccessDenied</Code></Error>", "403 Forbidden\r\n\r\n"]), Err(Error::Refused(403, "AccessDenied".into())));
        let says = |answer| sent(vec![answer]).unwrap_err().to_string();
        assert!(says("404 Not Found\r\n\r\n<Error><Code>NoSuchBucket</Code><Message>secret words</Message></Error>").starts_with("There is no bucket"));
        assert_eq!(says("503 Busy\r\n\r\n<Code>Slow<b>Down</Code>"), "The bucket answered with HTTP 503 (SlowbDown).");
        // A body that ends early never counts as written.
        let (connect, _asked) = bucket(vec!["200 OK\r\n\r\n"]);
        assert!(matches!(put(&connect, &aws(), "x", &mut &b"file"[..], 5, EMPTY), Err(Error::Broke(_))));
    }
}
