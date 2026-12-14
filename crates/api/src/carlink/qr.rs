//! The car-code enrolment QR (B.5, design P2.8): the `otpauth://` URI as an
//! SVG with one `<path>`, ECC medium. The page shows it as an `<img>` from a
//! data URL, never as inner HTML, and it is sent once with the enrolment.

use qrcodegen::{QrCode, QrCodeEcc};

/// Quiet zone, in modules (the QR standard asks for 4).
const BORDER: i32 = 4;

/// The SVG for `text`, or None when it does not fit in a QR code.
pub(crate) fn svg(text: &str) -> Option<String> {
    let qr = QrCode::encode_text(text, QrCodeEcc::Medium).ok()?;
    let size = qr.size();
    let dim = size + BORDER * 2;
    let mut path = String::new();
    for y in 0..size {
        for x in 0..size {
            if qr.get_module(x, y) {
                path.push_str(&format!("M{},{}h1v1h-1z", x + BORDER, y + BORDER));
            }
        }
    }
    Some(format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {dim} {dim}\" shape-rendering=\"crispEdges\">\
         <rect width=\"100%\" height=\"100%\" fill=\"#ffffff\"/>\
         <path d=\"{path}\" fill=\"#000000\"/></svg>"
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn one_path_and_nothing_from_the_text() {
        let uri = "otpauth://totp/Sentry%20USB:Anna?secret=JBSWY3DPEHPK3PXP&issuer=Sentry%20USB";
        let s = super::svg(uri).unwrap();
        assert!(s.starts_with("<svg "));
        assert_eq!(s.matches("<path").count(), 1);
        // The secret is drawn, never written as text.
        assert!(!s.contains("JBSWY3DP"));
        assert!(!s.contains("otpauth"));
        assert!(super::svg(&"x".repeat(5000)).is_none());
    }
}
