//! Generate an ID locally from a literal tag, for example `d` for a device.
//!
//! This example prints the complete ID, even for secret tags. It does not
//! create an entity or issue credentials in Nexigon Hub.

use std::str::FromStr;

use nexigon_ids::Id;
use nexigon_ids::Tag;

pub fn main() {
    let Some(tag) = std::env::args().nth(1) else {
        eprintln!("usage: generate-id <tag>");
        std::process::exit(1);
    };
    let Ok(tag) = Tag::from_str(&tag) else {
        eprintln!("{tag:?} is not a valid tag");
        std::process::exit(1);
    };
    let id = tag.generate();
    println!("{}", id.stringify());
}
