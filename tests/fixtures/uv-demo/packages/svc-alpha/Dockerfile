FROM python:3.12-slim
COPY . /app
RUN pip install uv && uv sync --frozen --no-dev --package svc-alpha
