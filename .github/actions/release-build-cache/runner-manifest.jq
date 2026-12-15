.artifactType == "application/vnd.boxlite.runner.v1"
and .annotations["org.opencontainers.image.version"] == $tag
and .annotations["org.opencontainers.image.revision"] == $sha
and (.layers | type == "array" and length == 1)
and .layers[0].mediaType == "application/gzip"
and .layers[0].digest == $archive
