//! Reads the two things a domain check needs from a certificate in DER: when it ends, and whether it signed itself.
//! Traefik shows its own self-signed certificate until Let's Encrypt gave one, so that one means "issuing".

/// One TLV of DER: the tag, the content and what follows.
fn tlv(der: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = der.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (len, rest) = match first {
        n if n < 0x80 => (n as usize, rest),
        // Long form: the low bits say how many bytes hold the length. Certificates need at most 4.
        n => {
            let count = (n & 0x7f) as usize;
            if count == 0 || count > 4 || rest.len() < count {
                return None;
            }
            (rest[..count].iter().fold(0usize, |len, b| len << 8 | *b as usize), &rest[count..])
        }
    };
    (rest.len() >= len).then(|| (tag, &rest[..len], &rest[len..]))
}

#[derive(Debug, PartialEq)]
pub struct Leaf {
    /// Seconds since 1970.
    pub expires: i64,
    pub self_signed: bool,
}

/// None when it is not a certificate this can read.
pub fn leaf(der: &[u8]) -> Option<Leaf> {
    const SEQUENCE: u8 = 0x30;
    let (SEQUENCE, cert, _) = tlv(der)? else { return None };
    let (SEQUENCE, tbs, _) = tlv(cert)? else { return None };
    // version [0] is there from v3 on; then serial, signature algorithm, issuer, validity, subject.
    let (tag, _, mut rest) = tlv(tbs)?;
    if tag == 0xa0 {
        rest = tlv(rest)?.2;
    }
    let (_, _, rest) = tlv(rest)?;
    let (_, issuer, rest) = tlv(rest)?;
    let (SEQUENCE, validity, rest) = tlv(rest)? else { return None };
    let (_, subject, _) = tlv(rest)?;
    let (_, _, after) = tlv(validity)?;
    let (tag, end, _) = tlv(after)?;
    Some(Leaf { expires: time(tag, end)?, self_signed: issuer == subject })
}

/// UTCTime (YYMMDDHHMMSSZ) or GeneralizedTime (YYYYMMDDHHMMSSZ), in UTC as certificates must be.
fn time(tag: u8, text: &[u8]) -> Option<i64> {
    let text = std::str::from_utf8(text).ok()?.strip_suffix('Z')?;
    let (year, rest) = match tag {
        0x17 if text.len() == 12 => {
            let yy: i64 = text[..2].parse().ok()?;
            (if yy < 50 { 2000 + yy } else { 1900 + yy }, &text[2..])
        }
        0x18 if text.len() == 14 => (text[..4].parse().ok()?, &text[4..]),
        _ => return None,
    };
    let n = |i: usize| rest.get(i..i + 2)?.parse::<i64>().ok();
    let (month, day, hour, minute, second) = (n(0)?, n(2)?, n(4)?, n(6)?, n(8)?);
    Some(days(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second)
}

/// Days since 1970-01-01 of a date in the proleptic Gregorian calendar.
fn days(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DER of one element.
    fn el(tag: u8, content: &[u8]) -> Vec<u8> {
        let len = content.len();
        let mut out = vec![tag];
        if len < 0x80 {
            out.push(len as u8);
        } else {
            out.extend([0x82, (len >> 8) as u8, len as u8]);
        }
        out.extend(content);
        out
    }

    fn cert(issuer: &str, subject: &str, end: (u8, &str), version: bool) -> Vec<u8> {
        let name = |cn: &str| el(0x30, &el(0x31, &el(0x30, &[el(0x06, &[0x55, 0x04, 0x03]), el(0x0c, cn.as_bytes())].concat())));
        let validity = el(0x30, &[el(0x17, b"250101000000Z"), el(end.0, end.1.as_bytes())].concat());
        let mut tbs = if version { el(0xa0, &el(0x02, &[2])) } else { vec![] };
        // Long enough for the long form of the length.
        tbs.extend([el(0x02, &[1; 20]), el(0x30, &el(0x06, &[0x2a; 9])), name(issuer), validity, name(subject), el(0x30, &[0; 200])].concat());
        el(0x30, &[el(0x30, &tbs), el(0x30, &el(0x06, &[0x2a; 9])), el(0x03, &[0; 64])].concat())
    }

    #[test]
    fn reads_the_end_and_who_signed_it() {
        assert_eq!(leaf(&cert("R11", "shop.test", (0x17, "270320120000Z"), true)), Some(Leaf { expires: 1_805_544_000, self_signed: false }));
        assert_eq!(leaf(&cert("TRAEFIK DEFAULT CERT", "TRAEFIK DEFAULT CERT", (0x18, "20270320120000Z"), false)), Some(Leaf { expires: 1_805_544_000, self_signed: true }));
        assert_eq!(leaf(&cert("R11", "old.test", (0x17, "991231235959Z"), true)).unwrap().expires, 946_684_799, "1999");
    }

    #[test]
    fn refuses_what_it_cannot_read() {
        let good = cert("R11", "shop.test", (0x17, "270320120000Z"), true);
        for bad in [&b""[..], &[0x30][..], &[0x30, 0x85, 1, 1, 1, 1, 1][..], &good[..good.len() / 2], &cert("R11", "x", (0x17, "2703201200Z"), true)[..]] {
            assert_eq!(leaf(bad), None);
        }
    }

    #[test]
    fn counts_days_like_the_calendar() {
        assert_eq!(days(1970, 1, 1), 0);
        assert_eq!(days(2000, 3, 1), 11_017);
        assert_eq!(days(2026, 12, 21), 20_808);
    }
}
