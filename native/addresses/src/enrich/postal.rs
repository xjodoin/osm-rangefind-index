use super::{coordinate, item, join, url, Record};
use anyhow::Result;
use rusqlite::{params, Connection, Statement};
use serde_json::{json, Value};

pub(super) struct Postal<'a> {
    area: Statement<'a>,
    place: Statement<'a>,
    source: Statement<'a>,
}

impl<'a> Postal<'a> {
    pub(super) fn new(db: &'a Connection) -> Result<Self> {
        db.execute_batch(
            "
            CREATE TABLE areas(
                country TEXT, code TEXT, lat REAL, lon REAL,
                south REAL, west REAL, north REAL, east REAL, samples INTEGER,
                addresses INTEGER, PRIMARY KEY(country,code)
            ) WITHOUT ROWID;
            CREATE TABLE places(
                country TEXT, code TEXT, city TEXT, state TEXT, samples INTEGER,
                PRIMARY KEY(country,code,city,state)
            ) WITHOUT ROWID;
            CREATE TABLE providers(
                country TEXT, code TEXT, priority INTEGER, name TEXT, url TEXT,
                PRIMARY KEY(country,code,priority)
            ) WITHOUT ROWID;
        ",
        )?;
        Ok(Self {
            area: db.prepare(
                "INSERT INTO areas VALUES(?1,?2,?3,?4,?3,?4,?3,?4,1,?5)
                ON CONFLICT(country,code) DO UPDATE SET
                    lat=lat+excluded.lat, lon=lon+excluded.lon,
                    south=min(south,excluded.south), west=min(west,excluded.west),
                    north=max(north,excluded.north), east=max(east,excluded.east),
                    samples=samples+1, addresses=addresses+excluded.addresses",
            )?,
            place: db.prepare(
                "INSERT INTO places VALUES(?,?,?,?,1)
                ON CONFLICT(country,code,city,state) DO UPDATE SET samples=samples+1",
            )?,
            source: db.prepare("INSERT OR IGNORE INTO providers VALUES(?,?,?,?,?)")?,
        })
    }

    pub(super) fn add(&mut self, i: usize, s: &Value, r: &Record, address: bool) -> Result<()> {
        let country = if r.country.is_empty() {
            "XX"
        } else {
            &r.country
        };
        self.area
            .execute(params![country, r.postcode, r.lat, r.lon, address])?;
        self.place
            .execute(params![country, r.postcode, r.city, r.state])?;
        self.source
            .execute(params![country, r.postcode, i, item(&s["name"]), url(s)])?;
        Ok(())
    }

    pub(super) fn documents(
        &self,
        db: &Connection,
        mut emit: impl FnMut(&str) -> Result<()>,
    ) -> Result<()> {
        let mut areas=db.prepare("SELECT country,code,lat,lon,south,west,north,east,samples,addresses FROM areas ORDER BY country,code")?;
        let mut places=db.prepare("SELECT city,state FROM places WHERE country=? AND code=? ORDER BY samples DESC,city,state")?;
        let mut providers = db.prepare(
            "SELECT name,url FROM providers WHERE country=? AND code=? ORDER BY priority",
        )?;
        let mut rows = areas.query([])?;
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            let code: String = row.get(1)?;
            let country = if key == "XX" { "" } else { key.as_str() };
            let mut cities = places.query([&key, &code])?;
            let mut sources = providers.query([&key, &code])?;
            let mut body = "postal code".to_owned();
            let mut primary = None;
            let mut aliases = Vec::new();
            while let Some(place) = cities.next()? {
                let city: String = place.get(0)?;
                let state: String = place.get(1)?;
                for s in [&city, &state] {
                    if !s.is_empty() {
                        body.push(' ');
                        body.push_str(s)
                    }
                }
                if primary.is_none() {
                    primary = Some((city, state))
                } else {
                    aliases.push(join(&[&code, &city], ", "))
                }
            }
            if !country.is_empty() {
                body.push(' ');
                body.push_str(country)
            }
            let (city, state) = primary.unwrap_or_default();
            let name = join(&[&code, &city], ", ");
            let mut source_names = Vec::new();
            let mut link = String::new();
            while let Some(provider) = sources.next()? {
                if source_names.is_empty() {
                    link = provider.get(1)?;
                }
                source_names.push(provider.get::<_, String>(0)?)
            }
            let source = source_names.join(", ");
            let id = format!(
                "postal/{}/{}",
                if country.is_empty() {
                    "unknown"
                } else {
                    country
                },
                code.replace(char::is_whitespace, "")
            );
            let mut doc = json!({"id":id});
            if !link.is_empty() {
                doc["url"] = json!(link)
            }
            doc["name"] = json!(name);
            doc["search_name"] = json!(name);
            if !aliases.is_empty() {
                doc["aliases"] = json!(aliases)
            }
            doc["postal_lookup"] = json!(code);
            doc["body"] = json!(body);
            if !city.is_empty() {
                doc["city"] = json!(city)
            }
            if !state.is_empty() {
                doc["state"] = json!(state)
            }
            doc["postcode"] = json!(code);
            if !country.is_empty() {
                doc["country"] = json!(country)
            }
            doc["source"] = json!(source);
            doc["category"] = json!("boundary");
            doc["type"] = json!("postal_code");
            let addresses: u64 = row.get(9)?;
            if addresses > 0 {
                doc["address_count"] = json!(addresses)
            }
            let samples: u64 = row.get(8)?;
            doc["sample_count"] = json!(samples);
            doc["bbox"] = json!([
                coordinate(row.get(4)?),
                coordinate(row.get(5)?),
                coordinate(row.get(6)?),
                coordinate(row.get(7)?)
            ]);
            doc["lat"] = coordinate(row.get::<_, f64>(2)? / samples as f64);
            doc["lon"] = coordinate(row.get::<_, f64>(3)? / samples as f64);
            emit(&serde_json::to_string(&doc)?)?;
        }
        Ok(())
    }
}
