import { serveWorkerJobs } from "../../shared/reusable-worker-entry";
import { runChunkEmbeddingWriter, type WriterJob } from "./chunk-embedding-worker-job";

serveWorkerJobs<WriterJob>((data, port) => runChunkEmbeddingWriter(data, port), false);
