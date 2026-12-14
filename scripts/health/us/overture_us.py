"""Read only US row groups from the public Overture release."""

from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import pyarrow.fs as fs
import pyarrow.parquet as pq
import pyarrow.compute as pc


def main():
    s = fs.S3FileSystem(region="us-west-2", anonymous=True)
    release = max(
        f.path
        for f in s.get_file_info(fs.FileSelector("overturemaps-us-west-2/release"))
        if f.type == fs.FileType.Directory
    )
    files = sorted(
        f.path
        for f in s.get_file_info(fs.FileSelector(release + "/theme=addresses/type=address"))
        if f.path.endswith(".parquet")
    )
    Path("overture").mkdir(exist_ok=True)

    def fetch(item):
        i, path = item
        f = pq.ParquetFile(path, filesystem=s, pre_buffer=True)
        col = f.schema.names.index("country")
        groups = []
        for j in range(f.num_row_groups):
            stats = f.metadata.row_group(j).column(col).statistics
            if not stats or stats.min <= "US" <= stats.max:
                groups.append(j)
        if not groups:
            return
        print(i, len(groups), flush=True)
        for j in groups:
            t = f.read_row_group(
                j,
                columns=[
                    "street",
                    "number",
                    "postcode",
                    "postal_city",
                    "geometry",
                    "country",
                    "sources.list.element.dataset",
                    "sources.list.element.license",
                ],
            )
            t = t.filter(pc.equal(t["country"], "US"))
            if len(t):
                pq.write_table(t, f"overture/{i}-{j}.parquet")

    with ThreadPoolExecutor(4) as pool:
        list(pool.map(fetch, enumerate(files)))
    if not list(Path("overture").glob("*.parquet")):
        raise ValueError("Empty Overture extract")
    Path("overture-release").write_text(release)


if __name__ == "__main__":
    main()
