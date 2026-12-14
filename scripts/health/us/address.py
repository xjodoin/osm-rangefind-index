"""Build geographic matches without substituting a ZIP centroid for a street address."""

from sources import STATES, connect, Path
import sys


def addresses():
    db = connect()
    for st, region in STATES.items():
        src = Path("../../address-sources/openaddresses-global/partitions") / (
            region + ".jsonl.gz"
        )
        before = src.stat()
        db.execute(
            f"""copy (select upper(trim(city)) city,left(postcode,5) zip, upper(trim(houseNumber||' '||street)) street,lat,lon from read_json('{src}',format='newline_delimited',columns={{id:'varchar',houseNumber:'varchar',street:'varchar',city:'varchar',postcode:'varchar',lat:'double',lon:'double'}})
        where starts_with(id,'us/{st.lower()}/') and (city!='' or postcode!='') and houseNumber!='' and street!='' and lat between 17 and 73 and (lon between -180 and -64 or lon between 170 and 180)) to 'stage/{st}.parquet' (format parquet)"""
        )
        if src.stat().st_ino != before.st_ino or src.stat().st_mtime_ns != before.st_mtime_ns:
            raise ValueError("Address source changed")
        print(st, flush=True)


def clinicians():
    db = connect()
    db.execute(
        """copy (select NPI,"Provider First Name" given,"Provider Last Name" surname, pri_spec specialty,"Facility Name" facility,adr_ln_1 street,adr_ln_2 suite,"City/Town" city,State,left("ZIP Code",5) zip,"Telephone Number" phone,adrs_id from read_csv('inputs/mj5m-pzi6.csv',all_varchar=true,header=true) where regexp_full_match(NPI,'[0-9]{10}') and "Provider First Name" is not null and "Provider Last Name" is not null and adr_ln_1 is not null and regexp_matches("ZIP Code",'^[0-9]{5}')) to 'stage/clinical.parquet' (format parquet)"""
    )
    print(
        db.execute(
            "select count(*),count(distinct NPI) from 'stage/clinical.parquet'"
        ).fetchall()
    )


if __name__ == "__main__":
    {"addresses": addresses, "clinicians": clinicians}[sys.argv[1]]()
