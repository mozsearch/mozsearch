# Bikeshed (https://github.com/speced/bikeshed), from mozsearch's fork, for its
# `bikeshed index`, which spec-analyze runs on Bikeshed specs' sources (see
# tools/src/spec_analyze/bikeshed.rs): nixpkgs' package with the fork's source.
{
  bikeshed,
  fetchFromGitHub,
  python3Packages,
}:

let
  # (Bikeshed 8 reads KDL 2 (`kdl.ParseConfig(version=2)`) and parses railroad
  # diagrams with railroad-diagrams' `railroad.parse`, which nixpkgs' versions
  # predate.)
  kdl-py = python3Packages.kdl-py.overridePythonAttrs rec {
    version = "1.5.1";
    src = python3Packages.fetchPypi {
      pname = "kdl_py";
      inherit version;
      hash = "sha256-byTK6z+jft4Ip5ac1JsBWubtUtZQKfYmygHI41k5EQU=";
    };
    # (Its sdist no longer has its tests; the import check remains.)
    doCheck = false;
  };
  railroad-diagrams = python3Packages.railroad-diagrams.overridePythonAttrs rec {
    version = "4.0.0";
    src = python3Packages.fetchPypi {
      pname = "railroad_diagrams";
      inherit version;
      hash = "sha256-XHeQtehvTMPRKFWM3wYVdnWLPBR4u+9ZfzdCozQCZAA=";
    };
    dependencies = [ kdl-py ];
  };
in
bikeshed.overridePythonAttrs {
  version = "8.0.3-mozsearch-index";
  src = fetchFromGitHub {
    owner = "mozsearch";
    repo = "bikeshed";
    # The `mozsearch-index-8` branch.
    rev = "052c1607904fd9f10997001af31f87c1f3173f3b";
    hash = "sha256-fI8rsIlx1+TxfmqIqfiPEepg9TuBtzAuB89lpI361S4=";
  };
  # (nixpkgs' patch removes a check of the installation which Bikeshed no
  # longer has.)
  patches = [ ];
  # (Bikeshed 8's requirements.txt; it no longer uses lxml, html5lib,
  # widlparser, Pygments, or json-home-client, which nixpkgs marks broken.)
  dependencies = with python3Packages; [
    aiofiles
    aiohttp
    alive-progress
    cddlparser
    isodate
    kdl-py
    pillow
    railroad-diagrams
    requests
    result
    tenacity
  ];
  # (Its tests build its test specs and compare their output, which the
  # fork's changes don't change; the import check remains.)
  doCheck = false;
}
