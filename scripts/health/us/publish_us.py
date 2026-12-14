"""Verify the complete US release before atomically promoting its manifest."""

from concurrent.futures import ThreadPoolExecutor
import gzip, hashlib, json, os, re
from pathlib import Path


def verify(folder, manifest):
    if manifest["country"] != "US" or manifest["version"] != 1 or not manifest["attribution"]:
        raise ValueError("Missing US metadata")

    def read(digest):
        if not re.fullmatch("[0-9a-f]{64}", digest):
            raise ValueError("Bad digest")
        data = (folder / (digest + ".json.gz")).read_bytes()
        if hashlib.sha256(data).hexdigest() != digest:
            raise ValueError("Invalid object")
        return json.loads(gzip.decompress(data))

    routing = read(manifest["routing"])
    if set(routing["areas"]) != {d for r in routing["routes"] for d in r[5]}:
        raise ValueError("Missing route")
    if sum(routing["areas"].values()) != manifest["counts"]["records"]:
        raise ValueError("Invalid count")
    from collections import Counter

    qualities = Counter()
    for key, count in routing["areas"].items():
        rows = read(key)
        if (
            not 0 < count <= 24000
            or len(rows) != count
            or any(
                len(r) != 12
                or r[3] not in routing["vocabulary"]
                or r[2] not in manifest["kinds"]
                or (r[7] is None) != (r[8] is None)
                or (
                    r[7] is not None
                    and (
                        r[10] not in range(10)
                        or not (
                            17 <= r[7] <= 73 and (-180 <= r[8] <= -64 or 170 <= r[8] <= 180)
                        )
                    )
                )
                for r in rows
            )
        ):
            raise ValueError("Invalid US records " + key)
        qualities.update("missing" if r[7] is None else str(r[10]) for r in rows)
    if "quality" in manifest and (
        qualities != manifest["quality"]
        or qualities["missing"] != manifest["counts"]["address_only"]
        or sum(qualities.values()) - qualities["missing"] != manifest["counts"]["mapped"]
    ):
        raise ValueError("Invalid location quality counts")
    return [*routing["areas"], manifest["routing"]]


def publish(folder, client, bucket, prefix):
    body = (folder / "manifest.json").read_bytes()
    meta = json.loads(body)
    keys = verify(folder, meta)
    root = (prefix.strip("/") + "/" if prefix.strip("/") else "") + "us/health/"
    manifest = dict(Bucket=bucket, Key=root + "manifest.json")
    try:
        obj = client.get_object(**manifest)
    except client.exceptions.NoSuchKey:
        condition = dict(IfNoneMatch="*")
    else:
        old = json.loads(obj["Body"].read())
        if old == meta:
            return
        if "quality" in old and (
            "quality" not in meta
            or meta["counts"]["mapped"] / meta["counts"]["records"]
            < old["counts"]["mapped"] / old["counts"]["records"] - 0.01
        ):
            raise ValueError("Location coverage regression")
        if old["built"] >= meta["built"] or any(
            meta["sources"].get(k, 0) < v * 0.85 for k, v in old["sources"].items()
        ):
            raise ValueError("Stale release or major source loss")
        condition = dict(IfMatch=obj["ETag"])

    def upload(digest):
        name = digest + ".json.gz"
        key = dict(Bucket=bucket, Key=root + name)
        data = (folder / name).read_bytes()
        if hashlib.sha256(data).hexdigest() != digest:
            raise ValueError("Local object changed")
        client.put_object(
            **key,
            Body=data,
            ContentType="application/octet-stream",
            CacheControl="public,max-age=31536000,immutable"
        )
        if hashlib.sha256(client.get_object(**key)["Body"].read()).hexdigest() != digest:
            raise ValueError("Uploaded checksum mismatch")

    with ThreadPoolExecutor(max_workers=12) as pool:
        for i, _ in enumerate(pool.map(upload, keys), 1):
            if i % 100 == 0:
                print("Verified", i, "of", len(keys), flush=True)
    places = (folder / "places.json").read_bytes()
    if len(json.loads(places)) < 35000:
        raise ValueError("Incomplete ZIP data")
    client.put_object(
        Bucket=bucket,
        Key=root + "places.json",
        Body=places,
        ContentType="application/json",
        CacheControl="public,max-age=3600",
    )
    if client.get_object(Bucket=bucket, Key=root + "places.json")["Body"].read() != places:
        raise ValueError("Failed US place verification")
    client.put_object(
        **manifest,
        **condition,
        Body=body,
        ContentType="application/json",
        CacheControl="no-cache"
    )
    print("Published", meta["built"], len(keys), flush=True)


if __name__ == "__main__":
    import boto3
    from botocore.config import Config

    client = boto3.client(
        "s3",
        endpoint_url=os.environ["R2_ENDPOINT"],
        region_name="auto",
        aws_access_key_id=os.environ["R2_ACCESS_KEY_ID"],
        aws_secret_access_key=os.environ["R2_SECRET_ACCESS_KEY"],
        config=Config(request_checksum_calculation="when_required", max_pool_connections=16),
    )
    publish(Path("output"), client, os.environ["R2_BUCKET"], os.getenv("R2_PREFIX", ""))
