use bitcask::{Bitcask, Options};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = Bitcask::open_with_options(
        "./example-data",
        Options {
            sync_on_write: true,
            ..Options::default()
        },
    )?;

    db.put(b"user:42", br#"{"name":"Ada","active":true}"#)?;
    db.put(b"user:99", br#"{"name":"Grace","active":false}"#)?;

    let ada = db.get(b"user:42")?.expect("user:42 should exist");
    println!("user:42 = {}", String::from_utf8_lossy(&ada));

    db.put(b"user:42", br#"{"name":"Ada Lovelace","active":true}"#)?;
    db.delete(b"user:99")?;

    println!("keys = {:?}", db.keys()?);
    println!("stats before merge = {:?}", db.stats()?);
    println!("merge = {:?}", db.merge()?);
    db.sync()?;

    Ok(())
}
