"""Read only professional names and public workplace information."""

import html
import json
import re
import time
from pathlib import Path
import requests
from requests.adapters import HTTPAdapter
from urllib3.util.retry import Retry

TC = "https://wwwapps.tc.gc.ca/Saf-Sec-Sur/4/mme-mdm/eng/marine-medical-examiners/"
CT = "https://clinicaltrials.gov/api/v2/"


def session():
    s = requests.Session()
    s.mount(
        "https://",
        HTTPAdapter(
            max_retries=Retry(
                total=3, backoff_factor=1, status_forcelist=[429, 500, 502, 503, 504]
            )
        ),
    )
    return s


def examiners(folder):
    s = session()

    def page(path):
        time.sleep(0.25)
        r = s.get(TC + path, timeout=35)
        r.raise_for_status()
        return html.unescape(r.content.decode("utf-8-sig"))

    names = {}
    for i in range(1, 51):
        doc = page("search-results?Page=" + str(i))
        _, end, total = map(
            int, re.search(r"Showing items (\d+) through (\d+) of (\d+)", doc).groups()
        )
        names.update(re.findall(r'/details/(\d+)">([^<]+)</a>', doc))
        if end == total:
            break
    if len(names) != total or total < 250:
        raise ValueError("Incomplete TC directory")
    with (folder / "examiners.ndjson").open("w") as out:
        for key, name in names.items():
            doc = page("details/" + key)
            fields = dict(re.findall(r"<b>([^<>]+)</b></div>\s*<div [^>]+>([^<>]+)</div>", doc))
            out.write(
                json.dumps(
                    [key, name]
                    + [
                        fields.get(k, "").strip()
                        for k in ("Street Address", "City", "Province", "Postal Code")
                    ]
                )
                + "\n"
            )


def trials(folder):
    s = session()
    r = s.get(CT + "version", timeout=30)
    r.raise_for_status()
    stamp = r.json()["dataTimestamp"]
    params = {
        "query.term": "AREA[LocationCountry]Canada",
        "filter.overallStatus": "RECRUITING,ACTIVE_NOT_RECRUITING,NOT_YET_RECRUITING,ENROLLING_BY_INVITATION",
        "fields": "NCTId,LocationFacility,LocationCity,LocationCountry,LocationState,LocationZip,LocationContactName,LocationContactRole,OverallOfficialName,OverallOfficialAffiliation,OverallOfficialRole,LastUpdatePostDate",
        "pageSize": 500,
        "countTotal": "true",
    }
    seen = set()
    with (folder / "trials.ndjson").open("w") as out:
        while True:
            r = s.get(CT + "studies", params=params, timeout=90)
            r.raise_for_status()
            data = r.json()
            if not seen:
                total = data["totalCount"]
            for study in data["studies"]:
                p = study["protocolSection"]
                nct = p["identificationModule"]["nctId"]
                seen.add(nct)
                module = p["contactsLocationsModule"]
                sites = module.get("locations", [])
                for site in sites:
                    if site.get("country") != "Canada" or not site.get("facility"):
                        continue
                    people = [
                        x
                        for x in site.get("contacts", [])
                        if x.get("role") in ("PRINCIPAL_INVESTIGATOR", "SUB_INVESTIGATOR")
                    ]
                    if len(sites) == 1:
                        people.extend(
                            x
                            for x in module.get("overallOfficials", [])
                            if x.get("role") == "PRINCIPAL_INVESTIGATOR"
                        )
                    for x in people:
                        if x.get("name"):
                            out.write(
                                json.dumps(
                                    [
                                        nct,
                                        p["statusModule"]["lastUpdatePostDateStruct"]["date"],
                                        x["name"],
                                        site["facility"],
                                        site.get("city", ""),
                                        site.get("state", ""),
                                        site.get("zip", ""),
                                    ]
                                )
                                + "\n"
                            )
            if not data.get("nextPageToken"):
                break
            params["pageToken"] = data["nextPageToken"]
            time.sleep(0.6)
    if len(seen) != total or len(seen) < 3000:
        raise ValueError("Incomplete trials")
    (folder / "trial-version").write_text(stamp)
