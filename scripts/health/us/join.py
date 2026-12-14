from sources import connect, STATES, Path
from vocabulary import CREDENTIAL, discipline, VOCAB
import sys


def prepare():
    db = connect()
    for (s,) in db.execute(
        "select distinct specialty from 'stage/clinical.parquet'"
    ).fetchall():
        if discipline(s) not in VOCAB:
            raise ValueError(s)
    db.execute("create table credentials(cred varchar,code varchar)")
    db.executemany("insert into credentials values (?,?)", list(CREDENTIAL.items()))
    # Active NPI also prevents importing stale Medicare rows for deactivated providers.
    db.execute("""create table active as select * from 'stage/npi.parquet'""")
    db.execute(
        """copy (select c.* from 'stage/clinical.parquet' c semi join active a on a.npi=c.npi and a.entity='1') to 'stage/active.parquet' (format parquet)"""
    )
    db.execute(
        """copy (select npi,given,surname,street,suite,city,state,zip,phone,code from active a join credentials c on lower(split_part(split_part(replace(trim(credential),'.',''),',',1),' ',1))=c.cred
    anti join (select distinct npi from 'stage/active.parquet') b using(npi)
    where entity='1' and given is not null and surname is not null and street is not null) to 'stage/additional.parquet' (format parquet)"""
    )
    print(db.execute("select count(*) from 'stage/additional.parquet'").fetchall(), flush=True)


def match(st):
    db = connect()
    db.execute(
        """create temp table sites as select distinct city,zip,street from (
    select city,zip,street from 'stage/active.parquet' where state=?
    union all select city,zip,street from 'stage/additional.parquet' where state=?
    union all select city,zip,street from 'stage/npi.parquet' where entity='2' and state=?
    union all select "City/Town","ZIP Code","Address" from read_csv('inputs/xubh-q36u.csv',all_varchar=true,header=true) where state=?)""",
        [st] * 4,
    )
    db.execute(
        f"""copy (with base as (select *,trim(regexp_replace(upper(street),' (SUITE|STE|APT|UNIT|BLDG|FL|FLOOR|#) .*$','')) addr from sites),
    variants as (select *,addr lookup from base union all
    select base.*,left(addr,length(addr)-length(short))||suffix lookup from base join (values ('ST','STREET'),('AVE','AVENUE'),('DR','DRIVE'),('RD','ROAD'),('BLVD','BOULEVARD'),('LN','LANE'),('CIR','CIRCLE'),('PKWY','PARKWAY'),('PL','PLACE'),('HWY','HIGHWAY'),('TER','TERRACE'),('CT','COURT'),('TPKE','TURNPIKE'),('CTR','CENTER'),('SQ','SQUARE')) t(short,suffix) on split_part(addr,' ',-1)=short),
    candidates as (select s.city,s.zip,s.street,a.lat,a.lon,case when a.zip=s.zip then 1 else 2 end quality from 'stage/{st}.parquet' a join variants s on a.street=s.lookup and ((a.zip=s.zip and a.zip!='') or (coalesce(a.zip,'')='' and a.city=upper(s.city) and s.city!=''))),
    best as (select * from candidates qualify quality=min(quality) over(partition by city,zip,street))
    select city,zip,street,round(avg(lat),6) lat,round(avg(lon),6) lon,min(quality) quality from best group by city,zip,street having max(lat)-min(lat)<0.0006 and max(lon)-min(lon)<0.0006) to 'stage/{st}.locations' (format parquet)"""
    )
    print(st, flush=True)


if __name__ == "__main__":
    if "prepare" in sys.argv:
        prepare()
    if "match" in sys.argv:
        for state in STATES:
            match(state)
