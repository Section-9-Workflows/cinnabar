FROM python@sha256:c0f2c86bffc717a7b42cb53ff6022ff5f51f25f355ef496fca4b06b316e78fcd

# Contract v3 neural inference service for Westmere (Xeon X5650: SSE4.2, no
# AVX/AVX2). CPU-only ONNX Runtime 1.20.1, the menu-v2 feature code, and a
# verified ONNX export. Depot builds linux/amd64; nothing is compiled on
# cluster nodes. One warm process, one brain connection.

ENV PIP_NO_CACHE_DIR=1 \
    PYTHONUNBUFFERED=1 \
    PYTHONDONTWRITEBYTECODE=1 \
    PYTHONPATH=/app \
    OMP_NUM_THREADS=2 \
    MKL_NUM_THREADS=2 \
    OPENBLAS_NUM_THREADS=2 \
    NEURAL_ORT_THREADS=2 \
    NEURAL_PORT=9000

WORKDIR /app

COPY requirements.txt /app/requirements.txt
RUN pip install --no-cache-dir --upgrade "pip==24.3.1" \
 && pip install --no-cache-dir -r /app/requirements.txt

COPY neural_brain /app/neural_brain
COPY neural_brain.onnx /app/neural_brain.onnx
COPY live_features.py /app/live_features.py
COPY inference_service.py /app/inference_service.py
COPY v3_features.py /app/v3_features.py
COPY model.sha256 /app/model.sha256
COPY model_metadata.json /app/model_metadata.json

RUN useradd --system --uid 10001 --home /nonexistent --shell /usr/sbin/nologin neural \
 && chown -R neural:neural /app

USER 10001:10001
EXPOSE 9000
CMD ["python3", "/app/inference_service.py"]
