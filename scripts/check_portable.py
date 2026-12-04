"""Check the Windows release executables before copying them to the shared folder."""
import argparse
from pathlib import Path

import pefile


def check(executable: Path) -> bool:
    with pefile.PE(str(executable)) as image:
        imports = {
            entry.dll.decode("ascii").lower()
            for table in ("DIRECTORY_ENTRY_IMPORT", "DIRECTORY_ENTRY_DELAY_IMPORT")
            for entry in getattr(image, table, [])
        }
        if image.FILE_HEADER.Machine != pefile.MACHINE_TYPE["IMAGE_FILE_MACHINE_AMD64"] or not imports:
            print(f"{executable.name}: expected an x64 Windows executable with imports")
            return False
        external_crt = sorted(name for name in imports if name.startswith(
            ("vcruntime", "msvcp", "msvcr", "concrt", "ucrtbase", "api-ms-win-crt-")
        ) and name != "msvcrt.dll")
        if external_crt:
            print(f"{executable.name}: external runtime imports: {', '.join(external_crt)}")
            return False
        print(f"{executable.name}: x64, no redistributable runtime imports")
        return True


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    directory = parser.parse_args().directory
    results = [check(directory / name) for name in ("Backup.exe", "Restore.exe")]
    raise SystemExit(0 if all(results) else 1)
