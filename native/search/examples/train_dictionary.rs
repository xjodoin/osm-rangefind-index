//! Regenerate the experimental RFPC dictionary from deterministic synthetic
//! records. Never train a client binary on a customer's index. Changing the
//! resulting digest requires a new dictionary ID and a compatible reader.
use anyhow::Result;
use serde_json::json;
use std::{
    fs,
    io::{Read, Write},
};
fn main() -> Result<()> {
    let work = tempfile::tempdir()?;
    let path = work.path().join("rows");
    let mut file = std::io::BufWriter::new(fs::File::create(&path)?);
    let mut seed = 48379021u64;
    let mut number = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        seed >> 32
    };
    for i in 0..24576 {
        let a = i < 12288;
        let group = i / 16;
        let street = format!(
            "{} {}",
            ["Rue", "Main St", "Street", "Avenida", "Straße", "Road", "通り", "Av."][group % 8],
            group
        );
        let city = format!("Town {}", i / 256);
        let house = (number() % 2000).to_string();
        let address = format!("{house} {street}, {city}, CA");
        let id = if a {
            format!("node/{}", number())
        } else {
            format!("addr/{:08x}{:08x}", number(), number())
        };
        let kind = [
            "restaurant",
            "cafe",
            "hotel",
            "parking",
            "bus_stop",
            "pharmacy",
            "shop",
            "bank",
        ][i % 8];
        let mut row = json!({"id":id,"name":if a{format!("{} {}",kind,number()%4000)}else{address.clone()},
            "source":if a{"osm"}else{"civic"},"country":"CA","city":city,"street":street,"house_number":house,"address":address,
            "lat":(450000000+number()%1000000) as f64/1e7,"lon":-((730000000+number()%2000000)as f64)/1e7,
            "type":if a{kind}else{"address"},"category":if a{"amenity"}else{"address"}});
        if a {
            row["url"] = json!(format!("https://www.openstreetmap.org/{id}"));
        }
        if a && i % 3 == 0 {
            for field in ["address", "city", "street", "house_number", "country"] {
                row[field] = json!(null);
            }
        }
        row["search_name"] = row["name"].clone();
        writeln!(file, "{row}")?;
    }
    drop(file);
    let out = work.path().join("out");
    rf_search::build(
        &path,
        &out,
        &json!({"docPageSize":8,"adaptiveDocPages":true,"mixedDocPages":true,"numericDocDeltas":true,"addressPagesV2":true,"osmDocs":12288}),
    )?;
    let dir = out.join("docs/page-packs");
    let mut files = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    files.sort_by_key(|f| f.file_name());
    let mut pages = Vec::new();
    for file in files {
        let data = fs::read(file.path())?;
        let mut src = &data[..];
        while !src.is_empty() {
            let mut page = Vec::new();
            flate2::bufread::GzDecoder::new(&mut src).read_to_end(&mut page)?;
            pages.push(page);
        }
    }
    let dict = zstd::dict::from_samples(&pages, 8192)?;
    std::io::stdout().write_all(&dict)?;
    Ok(())
}
