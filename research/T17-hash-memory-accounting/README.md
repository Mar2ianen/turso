# Hash memory accounting — research only

This preserves the T17.3 estimator candidate and its measured negative result. At 1M unique numeric values it activated spill and regressed time/RSS; it is not a production fix. The T17.6 profile identifies both `distinct_key_places` metadata and initial partition staging as costs. No new optimization is proposed here.
