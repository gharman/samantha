# Releasing

A tag starts `.github/workflows/release.yml`. It builds the wheel and the sdist,
runs the tests, installs the wheel in a clean venv on Linux and macOS with Python
3.12, 3.13, and 3.14, runs both demos and the chat there, and publishes to PyPI.
There is no PyPI token: PyPI trusts this workflow (trusted publishing).

## Once, before the first release

1. On PyPI, open *Your account > Publishing* and add a pending publisher for GitHub:
   project `samantha`, owner `gharman`, repository `samantha`, workflow
   `release.yml`, environment `pypi`.
2. In the GitHub repository, open *Settings > Environments* and make an environment
   with the name `pypi`. Add yourself as a required reviewer if each release must
   wait for your approval.

A pending publisher does not reserve the name. Until the first release is on PyPI,
someone else can take `samantha`, and the install line in the README would install
their package. Do the first release before you tell people to use that line.

If the name is taken, choose another distribution name (for example
`samantha-daemon`) in `pyproject.toml`, in this file, in the workflow's `url`, in
the README, in the guide, and in the hints in `src/samantha/demo.py`. The import
stays `import samantha`.

## Each release

1. Set `__version__` in `src/samantha/__init__.py`. The package takes its version
   from there.
2. Commit, and merge to `main`.
3. Tag that commit and push the tag:

   ```console
   git tag v0.1.0
   git push origin v0.1.0
   ```

The workflow stops if the tag is not `v` plus the version. To test the build with no
release, start the workflow by hand (*Actions > release > Run workflow*).

To run the package tests on your machine:

```console
python -m pip install build
python -m build
SAMANTHA_WHEEL="$(ls dist/*.whl)" python -m pytest tests/test_package.py
```
